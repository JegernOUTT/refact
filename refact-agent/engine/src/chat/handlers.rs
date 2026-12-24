use axum::extract::Path;
use axum::extract::Query;
use axum::extract::State;
use axum::http::{Response, StatusCode};
use futures::StreamExt;
use hyper::{body::Bytes, Body};
use serde::Serialize;
use std::collections::HashMap;
use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use tokio::sync::{broadcast, Mutex, OwnedSemaphorePermit, Semaphore};
use tokio_util::task::AbortOnDropHandle;

use crate::app_state::AppState;
use crate::call_validation::ChatMessage;
use crate::custom_error::ScratchError;
use crate::chat::native_decisions::native_engine_identity;

use super::content::{validate_content_with_attachments, validate_context_files};
use super::perf_diagnostics::{self, PerfComponent, PerfOutcome};
use super::queue::process_command_queue;
use super::queue::{
    resolve_worktree_setparams_update, worktree_activation_message, worktree_disabled_message,
};
use super::session::{get_or_create_session_with_trajectory, snapshot_with_agents_mode};
use super::trajectories::validate_trajectory_id;
use super::types::*;

#[path = "instant_settings.rs"]
pub(crate) mod instant_settings;

#[cfg(test)]
#[path = "author_ingress_tests.rs"]
mod author_ingress_tests;

#[cfg(test)]
mod agent_route_ingress_tests;
#[cfg(test)]
mod draft_settings_tests;
mod prompt_stop;

#[cfg(any(test, feature = "test-support"))]
pub mod open_chat_buddy_fixture;
#[cfg(test)]
mod open_chat_tests;
#[cfg(test)]
mod required_send_tests;
#[cfg(test)]
mod stop_tests;

#[derive(serde::Deserialize)]
pub struct QueuePriorityPatch {
    priority: bool,
}

const SNAPSHOT_CHUNK_TARGET_BYTES: usize = 1024 * 1024;
const SNAPSHOT_CHUNK_MAX_MESSAGES: usize = 32;
const SNAPSHOTS_PER_RESPONSE: usize = 4;

static SNAPSHOT_PREPARATIONS: std::sync::LazyLock<Arc<Semaphore>> =
    std::sync::LazyLock::new(|| Arc::new(Semaphore::new(4)));
static SNAPSHOT_ENCODERS: Semaphore = Semaphore::const_new(2);
type SnapshotResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct SnapshotBootstrap {
    initial: Bytes,
    chunks: Option<SnapshotChunks>,
}

struct SnapshotChunks {
    messages: std::vec::IntoIter<ChatMessage>,
    lengths: Vec<usize>,
}

#[derive(Serialize)]
struct SubscriptionSnapshotEnvelope {
    #[serde(flatten)]
    envelope: EventEnvelope,
    #[serde(skip_serializing_if = "Option::is_none")]
    engine_instance_id: Option<&'static str>,
}

#[derive(Serialize)]
struct SnapshotChunkEnvelope<'a> {
    chat_id: &'a str,
    #[serde(serialize_with = "serialize_snapshot_seq")]
    seq: u64,
    #[serde(rename = "type")]
    event_type: &'static str,
    chunk_index: usize,
    chunk_count: usize,
    messages: &'a [ChatMessage],
}

#[derive(Serialize)]
struct SnapshotEndEnvelope<'a> {
    chat_id: &'a str,
    #[serde(serialize_with = "serialize_snapshot_seq")]
    seq: u64,
    #[serde(rename = "type")]
    event_type: &'static str,
    chunk_count: usize,
    message_count: usize,
}

fn serialize_snapshot_seq<S>(seq: &u64, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_str(&seq.to_string())
}

struct SnapshotWriter<'a, W> {
    writer: W,
    cancelled: &'a AtomicBool,
}

impl<W: Write> Write for SnapshotWriter<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.cancelled.load(Ordering::Relaxed) {
            return Err(io::Error::other("snapshot encoding cancelled"));
        }
        self.writer.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

#[derive(Default)]
struct SnapshotByteCount(usize);

impl Write for SnapshotByteCount {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        if self.0 > SNAPSHOT_CHUNK_TARGET_BYTES {
            return Err(io::Error::other("oversized snapshot message"));
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn snapshot_frame(value: &impl Serialize, cancelled: &AtomicBool) -> serde_json::Result<Bytes> {
    let mut bytes = b"data: ".to_vec();
    serde_json::to_writer(
        SnapshotWriter {
            writer: &mut bytes,
            cancelled,
        },
        value,
    )?;
    bytes.extend_from_slice(b"\n\n");
    Ok(Bytes::from(bytes))
}

struct CancelSnapshotOnDrop(Arc<AtomicBool>);

impl Drop for CancelSnapshotOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

async fn snapshot_work<T: Send + 'static>(
    work: impl FnOnce(&AtomicBool) -> T + Send + 'static,
) -> SnapshotResult<T> {
    let permit = SNAPSHOT_ENCODERS.acquire().await?;
    let cancelled = Arc::new(AtomicBool::new(false));
    let _cancel_on_drop = CancelSnapshotOnDrop(cancelled.clone());
    let job = AbortOnDropHandle::new(tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work(&cancelled)
    }));
    Ok(job.await?)
}

#[derive(Default)]
struct SnapshotChunkPlan {
    lengths: Vec<usize>,
    index: usize,
    current_count: usize,
    current_bytes: usize,
}

impl SnapshotChunkPlan {
    fn measure_batch(&mut self, messages: &[ChatMessage], cancelled: &AtomicBool) {
        let mut batch_bytes = 0;
        for message in messages[self.index..]
            .iter()
            .take(SNAPSHOT_CHUNK_MAX_MESSAGES)
        {
            let mut size = SnapshotByteCount::default();
            let result = serde_json::to_writer(
                SnapshotWriter {
                    writer: &mut size,
                    cancelled,
                },
                message,
            );
            if cancelled.load(Ordering::Relaxed) {
                return;
            }
            let bytes = if size.0 > SNAPSHOT_CHUNK_TARGET_BYTES || result.is_ok() {
                size.0
            } else {
                SNAPSHOT_CHUNK_TARGET_BYTES
            };
            if self.current_count != 0
                && (self.current_count == SNAPSHOT_CHUNK_MAX_MESSAGES
                    || self.current_bytes.saturating_add(bytes) > SNAPSHOT_CHUNK_TARGET_BYTES)
            {
                self.lengths.push(self.current_count);
                self.current_count = 0;
                self.current_bytes = 0;
            }
            self.current_bytes = self.current_bytes.saturating_add(bytes);
            self.current_count += 1;
            self.index += 1;
            batch_bytes += bytes.min(SNAPSHOT_CHUNK_TARGET_BYTES);
            if batch_bytes >= SNAPSHOT_CHUNK_TARGET_BYTES {
                break;
            }
        }
    }

    fn finish(mut self) -> Vec<usize> {
        if self.current_count != 0 {
            self.lengths.push(self.current_count);
        }
        self.lengths
    }
}

async fn serialize_snapshot_bootstrap(
    chat_id: &Arc<str>,
    seq: u64,
    event: ChatEvent,
    messages: Option<Vec<ChatMessage>>,
    engine_instance_id: Option<&'static str>,
) -> SnapshotResult<SnapshotBootstrap> {
    let chunks = if let Some(mut messages) = messages {
        let mut plan = SnapshotChunkPlan::default();
        while plan.index < messages.len() {
            #[cfg(test)]
            let sizing_gate = tests::take_snapshot_sizing_gate(chat_id, seq);
            (plan, messages) = snapshot_work(move |cancelled| {
                #[cfg(test)]
                if let Some(gate) = sizing_gate {
                    gate.park();
                }
                plan.measure_batch(&messages, cancelled);
                (plan, messages)
            })
            .await?;
        }
        Some(SnapshotChunks {
            messages: messages.into_iter(),
            lengths: plan.finish(),
        })
    } else {
        None
    };

    let envelope = SubscriptionSnapshotEnvelope {
        envelope: EventEnvelope {
            chat_id: chat_id.to_string(),
            seq,
            event,
        },
        engine_instance_id,
    };
    let counts = chunks
        .as_ref()
        .map(|chunks| (chunks.lengths.len(), chunks.messages.len()));
    let initial = snapshot_work(move |cancelled| {
        if let Some((chunk_count, message_count)) = counts {
            let mut initial = serde_json::to_value(envelope)?;
            if let Some(object) = initial.as_object_mut() {
                object.insert("snapshot_chunked".into(), serde_json::json!(true));
                object.insert("chunk_count".into(), serde_json::json!(chunk_count));
                object.insert("message_count".into(), serde_json::json!(message_count));
            }
            snapshot_frame(&initial, cancelled)
        } else {
            snapshot_frame(&envelope, cancelled)
        }
    })
    .await??;
    Ok(SnapshotBootstrap {
        initial,
        chunks,
    })
}

fn snapshot_frames(
    bootstrap: SnapshotBootstrap,
    chat_id: Arc<str>,
    seq: u64,
) -> impl futures::Stream<Item = SnapshotResult<Bytes>> + Send {
    async_stream::try_stream! {
        yield bootstrap.initial;
        if let Some(SnapshotChunks { mut messages, lengths }) = bootstrap.chunks {
            let chunk_count = lengths.len();
            let message_count = messages.len();
            for (chunk_index, count) in lengths.into_iter().enumerate() {
                let chat_id = chat_id.clone();
                let frame;
                let encode = snapshot_work(move |cancelled| {
                    let frame = snapshot_frame(&SnapshotChunkEnvelope {
                        chat_id: &chat_id,
                        seq,
                        event_type: "snapshot_chunk",
                        chunk_index,
                        chunk_count,
                        messages: &messages.as_slice()[..count],
                    }, cancelled)?;
                    messages.by_ref().take(count).for_each(drop);
                    Ok::<_, serde_json::Error>((messages, frame))
                });
                (messages, frame) = AbortOnDropHandle::new(tokio::spawn(encode)).await???;
                yield frame;
            }
            yield snapshot_frame(&SnapshotEndEnvelope {
                chat_id: &chat_id,
                seq,
                event_type: "snapshot_end",
                chunk_count,
                message_count,
            }, &AtomicBool::new(false))?;
        }
    }
}

struct PreparedSubscriptionSnapshot {
    rx: broadcast::Receiver<Arc<String>>,
    seq: u64,
    closed: Arc<AtomicBool>,
    bootstrap: SnapshotBootstrap,
}

async fn prepare_subscription_snapshot(
    app: &AppState,
    session: &Arc<Mutex<ChatSession>>,
    chat_id: &Arc<str>,
    chunked: bool,
    recovery: bool,
    response_slots: &Arc<Semaphore>,
    preparations: Arc<Semaphore>,
) -> SnapshotResult<Option<(PreparedSubscriptionSnapshot, OwnedSemaphorePermit)>> {
    let response_slot = response_slots.clone().acquire_owned().await?;
    let job = prepare_snapshot_job(
        app.clone(),
        session.clone(),
        chat_id.clone(),
        chunked,
        recovery,
        preparations,
    );
    Ok(AbortOnDropHandle::new(tokio::spawn(job))
        .await??
        .map(|snapshot| (snapshot, response_slot)))
}

async fn prepare_snapshot_job(
    app: AppState,
    session: Arc<Mutex<ChatSession>>,
    chat_id: Arc<str>,
    chunked: bool,
    recovery: bool,
    preparations: Arc<Semaphore>,
) -> SnapshotResult<Option<PreparedSubscriptionSnapshot>> {
    let (_preparing, rx, seq, closed, messages, snapshot) = loop {
        let preparing = preparations.acquire().await?;
        let inputs = session
            .try_lock()
            .map(|locked| {
                (
                    locked.thread.clone(),
                    locked.active_command.allowed_tools.clone(),
                    locked.active_command.model_override.clone(),
                )
            })
            .ok();
        let Some((thread, allowed, model_override)) = inputs else {
            drop(preparing);
            drop(session.lock().await);
            continue;
        };
        let status =
            super::generation::compute_code_mode_status(&app, &thread, model_override.as_deref())
                .await;
        let captured = snapshot_work({
            let session = session.clone();
            let app = app.clone();
            move |cancelled| {
                if cancelled.load(Ordering::Relaxed) {
                    return Ok(None);
                }
                let mut session = session.try_lock()?;
                if crate::tools::tools_list::same_provider_thread(&session.thread, &thread)
                    && session.active_command.allowed_tools == allowed
                    && session.active_command.model_override == model_override
                {
                    session.set_code_mode_status(status);
                }
                if recovery && session.closed {
                    return Ok(None);
                }
                // Subscribe before reading the sequence and capturing the immutable snapshot.
                let rx = session.subscribe();
                let seq = session.event_seq;
                let messages = chunked.then(|| session.snapshot_messages());
                let snapshot = snapshot_with_agents_mode(app, &session, !chunked);
                Ok::<_, tokio::sync::TryLockError>(Some((
                    rx,
                    seq,
                    session.closed_flag.clone(),
                    messages,
                    snapshot,
                )))
            }
        })
        .await?;
        match captured {
            Ok(Some((rx, seq, closed, messages, snapshot))) => {
                break (preparing, rx, seq, closed, messages, snapshot);
            }
            Ok(None) => return Ok(None),
            Err(_) => {
                drop(preparing);
                drop(session.lock().await);
            }
        }
    };
    let (snapshot, background_agents) = snapshot.await;
    let started_at = perf_diagnostics::is_enabled().then(Instant::now);
    let result = serialize_snapshot_bootstrap(
        &chat_id,
        seq,
        snapshot,
        messages,
        (!recovery).then(native_engine_identity),
    )
    .await;
    if let Some(started_at) = started_at {
        record_sse_serialize(
            &chat_id,
            if result.is_ok() {
                PerfOutcome::Success
            } else {
                PerfOutcome::Failure
            },
            started_at
                .elapsed()
                .as_micros()
                .try_into()
                .unwrap_or(u64::MAX),
            result
                .as_ref()
                .ok()
                .map(|bootstrap| (bootstrap.initial.len() - b"data: \n\n".len()) as u64),
        );
    }
    drop(_preparing);
    session
        .lock()
        .await
        .upsert_background_agents(background_agents);
    Ok(Some(PreparedSubscriptionSnapshot {
        rx,
        seq,
        closed,
        bootstrap: result?,
    }))
}

fn command_error_response(status: StatusCode, code: &str, error: String) -> Response<Body> {
    let body = serde_json::to_string(&serde_json::json!({
        "code": code,
        "error": error,
    }))
    .unwrap_or_else(|_| r#"{"code":"command_error","error":"command failed"}"#.to_string());
    Response::builder()
        .status(status)
        .header("Content-Type", "application/json")
        .body(Body::from(body))
        .unwrap()
}

fn spawn_pending_background_agent_flush(app: AppState, chat_id: String) {
    tokio::spawn(async move {
        let _ = crate::agents::push::flush_pending_pushes_for_parent(app, &chat_id).await;
    });
}

fn record_lagged_recovery(chat_id: &str, outcome: PerfOutcome, elapsed_us: u64, skipped: u64) {
    perf_diagnostics::record(
        PerfComponent::SseLagged,
        Some(chat_id),
        outcome,
        elapsed_us,
        None,
        Some(skipped),
        None,
    );
}

fn record_sse_serialize(
    chat_id: &str,
    outcome: PerfOutcome,
    elapsed_us: u64,
    size_bytes: Option<u64>,
) {
    perf_diagnostics::record(
        PerfComponent::SseSerialize,
        Some(chat_id),
        outcome,
        elapsed_us,
        size_bytes,
        None,
        None,
    );
}

const SUBSCRIPTION_CLOSED_MESSAGE_MAX_CHARS: usize = 160;

#[derive(Serialize)]
struct SubscriptionClosedEnvelope<'a> {
    chat_id: &'a str,
    #[serde(rename = "type")]
    event_type: &'static str,
    reason: &'static str,
    retryable: bool,
    message: String,
}

/// Builds the terminal multiplex frame for one chat. The message is derived only from the
/// HTTP status class, never from the underlying error text, so it cannot leak paths or secrets.
fn subscription_closed_frame(
    chat_id: &str,
    reason: &'static str,
    retryable: bool,
    message: String,
) -> String {
    let message: String = message
        .chars()
        .take(SUBSCRIPTION_CLOSED_MESSAGE_MAX_CHARS)
        .collect();
    let json = serde_json::to_string(&SubscriptionClosedEnvelope {
        chat_id,
        event_type: "subscription_closed",
        reason,
        retryable,
        message,
    })
    .unwrap_or_else(|_| {
        format!(
            r#"{{"chat_id":{},"type":"subscription_closed","reason":"{}","retryable":{},"message":"subscription closed"}}"#,
            serde_json::Value::String(chat_id.to_string()),
            reason,
            retryable
        )
    });
    format!("data: {}\n\n", json)
}

fn subscription_retryable(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::REQUEST_TIMEOUT
            | StatusCode::TOO_MANY_REQUESTS
            | StatusCode::BAD_GATEWAY
            | StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::GATEWAY_TIMEOUT
    )
}

fn subscription_unavailable_frame(chat_id: &str, error: &ScratchError) -> String {
    let status = error.status_code;
    let retryable = subscription_retryable(status);
    let message = format!(
        "chat subscription unavailable: {} {}",
        status.as_u16(),
        status.canonical_reason().unwrap_or("error")
    );
    subscription_closed_frame(chat_id, "unavailable", retryable, message)
}

type MultiplexItem = Result<hyper::body::Bytes, Box<dyn std::error::Error + Send + Sync>>;

/// Multiplexes per-chat subscription bodies. With `per_chat_close`, a chat whose stream ends
/// or cannot be prepared emits exactly one `subscription_closed` frame and finishes without an
/// `Err` item, so the remaining chats keep streaming and the response reaches EOF once every
/// chat has finished. Without it, such a chat yields an `Err` item that aborts the response.
fn multiplex_chat_subscriptions<F, Fut>(
    chat_ids: Vec<String>,
    per_chat_close: bool,
    subscribe: F,
) -> Body
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<Response<Body>, ScratchError>> + Send + 'static,
{
    type ChatBodyStream = std::pin::Pin<Box<dyn futures::Stream<Item = MultiplexItem> + Send>>;

    let streams = chat_ids.into_iter().map(|id| {
        let prepare = subscribe(id.clone());
        Box::pin(async_stream::stream! {
            match prepare.await {
                Ok(response) => {
                    let mut body = response.into_body();
                    while let Some(chunk) = body.next().await {
                        match chunk {
                            Ok(bytes) => yield Ok::<_, Box<dyn std::error::Error + Send + Sync>>(bytes),
                            Err(error) if per_chat_close => {
                                tracing::warn!(chat_id = %id, %error, "multiplex chat subscription body failed");
                                break;
                            }
                            Err(error) => yield Err(Box::new(error) as Box<dyn std::error::Error + Send + Sync>),
                        }
                    }
                    if per_chat_close {
                        yield Ok(hyper::body::Bytes::from(subscription_closed_frame(
                            &id,
                            "ended",
                            true,
                            "chat subscription ended".to_string(),
                        )));
                    } else {
                        yield Err(Box::new(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "chat subscription ended")) as Box<dyn std::error::Error + Send + Sync>);
                    }
                }
                Err(error) => {
                    tracing::warn!(chat_id = %id, %error, "multiplex chat subscription preparation failed");
                    if per_chat_close {
                        yield Ok(hyper::body::Bytes::from(subscription_unavailable_frame(&id, &error)));
                    } else {
                        yield Err(Box::new(std::io::Error::other("chat subscription preparation failed")) as Box<dyn std::error::Error + Send + Sync>);
                    }
                }
            }
        }) as ChatBodyStream
    });
    Body::wrap_stream(futures::stream::select_all(streams))
}

pub async fn handle_v1_chats_subscribe_many(
    State(app): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<HashMap<String, String>>,
) -> Result<Response<Body>, ScratchError> {
    let chat_ids: Vec<String> = params
        .get("chat_ids")
        .and_then(|value| serde_json::from_str(value).ok())
        .ok_or_else(|| {
            ScratchError::new(
                StatusCode::BAD_REQUEST,
                "chat_ids must be a JSON array".into(),
            )
        })?;
    if chat_ids.is_empty() || chat_ids.len() > 128 {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            "chat_ids must contain 1 to 128 IDs".into(),
        ));
    }
    for id in &chat_ids {
        validate_trajectory_id(id)?;
    }
    let mut seen = std::collections::HashSet::new();
    let chat_ids: Vec<String> = chat_ids
        .into_iter()
        .filter(|id| seen.insert(id.clone()))
        .collect();
    let per_chat_close = params
        .get("per_chat_close")
        .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"));
    let response_slots = Arc::new(Semaphore::new(SNAPSHOTS_PER_RESPONSE));
    let body = multiplex_chat_subscriptions(chat_ids, per_chat_close, move |id| {
        let app = app.clone();
        let mut params = params.clone();
        params.insert("chat_id".into(), id);
        subscribe_chat(app, params, response_slots.clone())
    });
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "text/event-stream")
        .header("Cache-Control", "no-cache")
        .header("Connection", "keep-alive")
        .body(body)
        .unwrap())
}

pub async fn handle_v1_chat_subscribe(
    State(app): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<HashMap<String, String>>,
) -> Result<Response<Body>, ScratchError> {
    subscribe_chat(app, params, Arc::new(Semaphore::new(1))).await
}

async fn subscribe_chat(
    app: AppState,
    params: HashMap<String, String>,
    response_slots: Arc<Semaphore>,
) -> Result<Response<Body>, ScratchError> {
    let chat_id = params
        .get("chat_id")
        .ok_or_else(|| ScratchError::new(StatusCode::BAD_REQUEST, "chat_id required".to_string()))?
        .clone();
    let chunked_snapshot = params
        .get("snapshot_chunks")
        .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"));
    validate_trajectory_id(&chat_id)?;

    let sessions = app.chat.sessions.clone();

    let session_arc =
        get_or_create_session_with_trajectory(app.clone(), &sessions, &chat_id).await?;
    let (needs_task_goal, version) = {
        let mut session = session_arc.lock().await;
        let executable = super::session_runtime::lock_live_worker_open(&app, &mut session)
            .await
            .is_ok();
        (
            executable && !session.closed && session.task_goal_messages.is_none(),
            session.trajectory_version,
        )
    };
    if needs_task_goal {
        if let Err(error) =
            crate::tasks::goal::hydrate_session_task_goal(app.gcx.clone(), &session_arc).await
        {
            tracing::warn!(%chat_id, %error, "Task goal hydration before snapshot refused");
        } else if session_arc.lock().await.trajectory_version != version {
            super::trajectories::maybe_save_trajectory_background(app.clone(), session_arc.clone());
        }
    }
    spawn_pending_background_agent_flush(app.clone(), chat_id.clone());
    let chat_id = Arc::<str>::from(chat_id);
    let (
        PreparedSubscriptionSnapshot {
            mut rx,
            seq,
            closed,
            bootstrap,
        },
        response_slot,
    ) = match prepare_subscription_snapshot(
        &app,
        &session_arc,
        &chat_id,
        chunked_snapshot,
        false,
        &response_slots,
        SNAPSHOT_PREPARATIONS.clone(),
    )
    .await
    {
        Ok(Some(snapshot)) => snapshot,
        result => {
            tracing::error!(%chat_id, error = ?result.err(), "Failed to serialize initial SSE snapshot");
            return Err(ScratchError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "snapshot serialization failed".to_string(),
            ));
        }
    };

    let stream = async_stream::stream! {
        {
            let _response_slot = response_slot;
            let frames = snapshot_frames(bootstrap, chat_id.clone(), seq);
            tokio::pin!(frames);
            while let Some(frame) = frames.next().await {
                match frame {
                    Ok(bytes) => yield Ok::<_, std::convert::Infallible>(bytes),
                    Err(error) => {
                        tracing::error!(%chat_id, %error, "Failed to stream initial SSE snapshot");
                        return;
                    }
                }
            }
        }

        let mut heartbeat_interval = tokio::time::interval(std::time::Duration::from_secs(15));
        heartbeat_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                result = rx.recv() => {
                    match result {
                        Ok(json) => yield Ok(Bytes::from(format!("data: {}\n\n", json))),
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            let started_at = perf_diagnostics::is_enabled().then(Instant::now);
                            tracing::info!(%chat_id, skipped, "SSE subscriber lagged, sending fresh snapshot");
                            let start = prepare_subscription_snapshot(&app, &session_arc, &chat_id, chunked_snapshot, true, &response_slots, SNAPSHOT_PREPARATIONS.clone()).await;
                            if let Some(started_at) = started_at.filter(|_| !matches!(&start, Ok(None))) {
                                record_lagged_recovery(
                                    &chat_id,
                                    if start.is_ok() { PerfOutcome::Success } else { PerfOutcome::Failure },
                                    started_at.elapsed().as_micros().try_into().unwrap_or(u64::MAX),
                                    skipped,
                                );
                            }
                            let (PreparedSubscriptionSnapshot { rx: next_rx, seq, bootstrap, .. }, _response_slot) = match start {
                                Ok(Some(snapshot)) => snapshot,
                                Ok(None) => break,
                                Err(error) => {
                                    tracing::error!(%chat_id, %error, "Failed to serialize SSE recovery snapshot");
                                    break;
                                }
                            };
                            rx = next_rx;
                            let frames = snapshot_frames(bootstrap, chat_id.clone(), seq);
                            tokio::pin!(frames);
                            while let Some(frame) = frames.next().await {
                                match frame {
                                    Ok(bytes) => yield Ok(bytes),
                                    Err(error) => {
                                        tracing::error!(%chat_id, %error, "Failed to stream SSE recovery snapshot");
                                        return;
                                    }
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                _ = heartbeat_interval.tick() => {
                    if closed.load(Ordering::Relaxed) {
                        break;
                    }
                    yield Ok(Bytes::from(format!(": hb {}\n\n", chrono::Utc::now().timestamp())));
                }
            }
        }
    };

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "text/event-stream")
        .header("Cache-Control", "no-cache")
        .header("Connection", "keep-alive")
        .body(Body::wrap_stream(stream))
        .unwrap())
}

pub async fn handle_v1_chat_app_workspace(
    State(app): State<AppState>,
    Path(chat_id): Path<String>,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    validate_trajectory_id(&chat_id)?;
    let request: CommandRequest = serde_json::from_slice(&body_bytes)
        .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, format!("Invalid JSON: {}", e)))?;
    if !matches!(request.command, ChatCommand::SetAppWorkspace { .. }) {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            "Only set_app_workspace is accepted by this endpoint".to_string(),
        ));
    }
    drop(request);
    handle_v1_chat_command(State(app), Path(chat_id), body_bytes).await
}

/// Pausing, stopping or removing the goal also cancels a waiting or attempting recovery, which
/// could revive it.
pub fn cancel_recovery_for_goal_stop(session: &mut ChatSession) {
    if !(session.runtime.recovery.as_ref().is_some_and(|r| {
        matches!(
            r.state,
            refact_core::recovery::RecoveryState::Waiting
                | refact_core::recovery::RecoveryState::Attempting
        )
    }) && session.goal.is_some())
    {
        return;
    }
    if let Some(budget) = &session.recovery_budget {
        budget.cancel();
    }
    session.preserve_interrupted_recovery_output();
    if let Some(mut record) = session.runtime.recovery.clone() {
        record.state = refact_core::recovery::RecoveryState::Cancelled;
        record.revision = record.revision.saturating_add(1);
        record.next_retry_at_ms = None;
        record.terminal_reason = Some("goal_control".into());
        session.update_recovery(Some(record));
    }
    session.abort_stream();
}

/// Stops the current generation of a locked chat, as the Abort command of the command route does;
/// true when the trajectory must be saved after the lock is released.
pub(crate) fn abort_chat_locked(session: &mut ChatSession, request_id: &str) -> bool {
    session.apply_priority_abort();
    let should_save_trajectory = session.trajectory_dirty;
    session.remember_accepted_request(request_id);
    session.emit(ChatEvent::Ack {
        client_request_id: request_id.to_string(),
        accepted: true,
        result: Some(serde_json::json!({"aborted": true})),
    });
    should_save_trajectory
}

/// Stops only the current run of a locked chat: its goal pursuit and assignments stay as they
/// are. True when the trajectory must be saved after the lock is released.
pub fn abort_run_locked(session: &mut ChatSession, request_id: &str) -> bool {
    let run = session.current_run();
    session.apply_run_abort();
    let should_save_trajectory = session.trajectory_dirty;
    session.remember_accepted_request(request_id);
    session.emit(ChatEvent::Ack {
        client_request_id: request_id.to_string(),
        accepted: true,
        result: Some(serde_json::json!({"aborted": true, "run": run})),
    });
    should_save_trajectory
}

/// Removes one queued command, as the cancel-queued route does; false when it was not queued.
pub fn cancel_queued_locked(
    session: &mut ChatSession,
    chat_id: &str,
    client_request_id: &str,
) -> bool {
    let initial_len = session.command_queue.len();
    let mut guarded_retry = false;
    session.command_queue.retain(|request| {
        if request.client_request_id != client_request_id {
            return true;
        }
        guarded_retry |= super::queue::is_guarded_retry(&request.command);
        false
    });
    if session.command_queue.len() < initial_len {
        let admitted_send = session.has_queued_settings_pin(client_request_id);
        session.clear_queue_timestamp(client_request_id);
        super::app_context::release(chat_id, client_request_id);
        if admitted_send {
            session.publish_send_event(refact_chat_api::SendEvent::SubmissionCancelled {
                request_id: client_request_id.to_owned(),
                reason: "cancelled_before_preparation".into(),
            });
        }
        if guarded_retry {
            super::queue::reject_guard(
                session,
                client_request_id,
                "Retry cancelled before it was applied.".into(),
            );
        }
        session.touch();
        session.emit_queue_update();
        session.queue_notify.notify_one();
        true
    } else {
        false
    }
}

pub(super) fn strip_agent_route_fields(fields: &mut serde_json::Map<String, serde_json::Value>) {
    for key in ["route", "delivery_receipt", "delivery_receipts"] {
        fields.shift_remove(key);
    }
    if let Some(calls) = fields
        .get_mut("python")
        .and_then(|python| python.get_mut("calls"))
        .and_then(serde_json::Value::as_array_mut)
    {
        for call in calls {
            if let Some(extra) = call
                .pointer_mut("/native/extra")
                .and_then(serde_json::Value::as_object_mut)
            {
                strip_agent_route_fields(extra);
            }
        }
    }
}

fn strip_client_agent_routes(command: &mut ChatCommand) {
    match command {
        ChatCommand::DeliverMessages {
            delivery,
        } => {
            delivery.route = None;
            for message in &mut delivery.messages {
                strip_agent_route_fields(&mut message.extra);
            }
        }
        ChatCommand::RestoreMessages {
            messages,
        } => {
            for message in messages
                .iter_mut()
                .filter_map(serde_json::Value::as_object_mut)
            {
                strip_agent_route_fields(message);
            }
        }
        _ => {}
    }
}

fn command_kind(body: &[u8]) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Kind {
        #[serde(rename = "type")]
        kind: String,
    }
    serde_json::from_slice::<Kind>(body)
        .ok()
        .map(|kind| kind.kind)
}

pub async fn handle_v1_create_chat(
    State(app): State<AppState>,
    body_bytes: Bytes,
) -> Response<Body> {
    create_chat(app, body_bytes, None).await
}

pub async fn handle_v1_create_review_chat(
    State(app): State<AppState>,
    body_bytes: Bytes,
) -> Response<Body> {
    create_chat(app, body_bytes, Some("review")).await
}

pub async fn handle_v1_create_setup_chat(
    State(app): State<AppState>,
    Path(target): Path<String>,
    body_bytes: Bytes,
) -> Response<Body> {
    // Retain the legacy policy for each setup task without accepting arbitrary profiles.
    let profile = match target.as_str() {
        "project" => "setup",
        "skills" => "setup_skills",
        "instructions" => "setup_agents_md",
        "mcp" => "setup_mcp",
        "commands" => "setup_commands",
        "subagents" => "setup_subagents",
        "hooks" => "setup_hooks",
        "knowledge" => "setup_knowledge",
        _ => {
            return command_error_response(
                StatusCode::NOT_FOUND,
                "unknown_setup_target",
                "Unknown project setup target.".into(),
            )
        }
    };
    create_chat(app, body_bytes, Some(profile)).await
}

async fn create_chat(app: AppState, body_bytes: Bytes, workflow: Option<&str>) -> Response<Body> {
    use refact_chat_api::{CreateChatRequest, CreateChatResponse, CreateChatStatus};
    use super::session_runtime::create_fresh_ordinary_chat;
    use super::versioned_settings::OrdinaryPatch;

    if app.runtime.shutdown_flag.load(Ordering::Acquire) {
        return engine_stopping_response();
    }
    let request = match serde_json::from_slice::<CreateChatRequest>(&body_bytes) {
        Ok(request) => request,
        Err(_) => {
            return command_error_response(
                StatusCode::BAD_REQUEST,
                "invalid_command",
                "Invalid create chat request".into(),
            )
        }
    };
    if let Err(error) = validate_request_id(&request.client_request_id) {
        return command_error_response(StatusCode::BAD_REQUEST, "invalid_command", error);
    }
    if request
        .title
        .as_ref()
        .is_some_and(|title| title.len() > 1024 || title.contains('\0'))
    {
        return command_error_response(
            StatusCode::BAD_REQUEST,
            "invalid_title",
            "Invalid chat title".into(),
        );
    }
    let mut seed = match request
        .seed
        .as_ref()
        .map(OrdinaryPatch::normalize)
        .transpose()
    {
        Ok(seed) => seed,
        Err(error) => {
            let (status, code, message) = super::draft_settings::DraftError::Patch(error).wire();
            return command_error_response(status, code, message);
        }
    };
    if let Some(profile) = workflow {
        if request.seed.is_some() {
            return command_error_response(
                StatusCode::BAD_REQUEST,
                "invalid_command",
                "This action does not accept chat settings overrides.".into(),
            );
        }
        let mut fields = serde_json::json!({"mode": profile});
        if profile.starts_with("setup") {
            fields["auto_enrichment_enabled"] = serde_json::json!(false);
        }
        seed = Some(OrdinaryPatch::normalize(&fields).expect("valid internal workflow settings"));
    }
    let open_review = workflow == Some("review");
    match create_fresh_ordinary_chat(&app, seed.as_ref(), request.title, open_review).await {
        Ok((chat_id, settings_revision)) => json_command_response(
            StatusCode::OK,
            serde_json::json!(CreateChatResponse {
                status: CreateChatStatus::Created,
                chat_id,
                settings_revision,
                client_request_id: request.client_request_id,
            }),
        ),
        Err(error) => fresh_chat_error_response(error),
    }
}

fn fresh_chat_error_response(error: super::session_runtime::FreshChatError) -> Response<Body> {
    use super::session_runtime::FreshChatError;
    match error {
        FreshChatError::NotReady => command_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "chat_settings_not_ready",
            "Published chat settings are not ready yet.".into(),
        ),
        FreshChatError::StorageUnavailable(reason) => command_error_response(
            StatusCode::CONFLICT, "chat_storage_unavailable",
            format!("Chat history cannot be stored ({reason}). Make sure the trajectories folder is a real directory, then try again."),
        ),
        FreshChatError::ReviewProjectRequired => command_error_response(
            StatusCode::CONFLICT, "review_project_required", "Open a project before starting a review.".into(),
        ),
        FreshChatError::Closing => command_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "chat_storage_closing",
            "Chat storage is closing.".into(),
        ),
        FreshChatError::Invalid(error) => {
            let (status, code, message) = error.wire();
            command_error_response(status, code, message)
        }
    }
}

async fn handle_adopt_goal_work(
    app: &AppState,
    chat_id: &str,
    request: refact_chat_api::send::AdoptGoalWorkRequest,
) -> Result<Response<Body>, ScratchError> {
    use super::goal_retention::{adopt_for_saved_receiver, adoption_target};

    if let Err(error) = validate_request_id(&request.client_request_id) {
        return Ok(command_error_response(
            StatusCode::BAD_REQUEST,
            "invalid_command",
            error,
        ));
    }
    let (key, revision) = match adoption_target(&request) {
        Ok(target) => target,
        Err(error) => {
            return Ok(command_error_response(
                StatusCode::BAD_REQUEST,
                "invalid_goal_reference",
                error,
            ))
        }
    };
    if app.runtime.shutdown_flag.load(Ordering::Acquire) {
        return Ok(engine_stopping_response());
    }
    let caller = crate::coordination::scope::operator_caller(app)
        .await
        .map_err(|_| {
            ScratchError::new(
                StatusCode::FORBIDDEN,
                "No authorized project is available".into(),
            )
        })?;
    let sessions = &app.chat.sessions;
    let receiver = sessions.read().await.get(chat_id).cloned();
    let Some(receiver) = receiver else {
        return Ok(command_error_response(
            StatusCode::CONFLICT,
            "receiver_not_open",
            "Open the saved receiver before adopting work".into(),
        ));
    };
    match adopt_for_saved_receiver(app, &receiver, &caller.source_root, None, &key, revision).await
    {
        Ok(receipt) => Ok(json_command_response(
            StatusCode::OK,
            serde_json::json!(receipt),
        )),
        Err(error) => Ok(command_error_response(
            StatusCode::CONFLICT,
            "adoption_refused",
            error,
        )),
    }
}

async fn handle_read_goal_work(
    app: &AppState,
    chat_id: &str,
    request: refact_chat_api::send::ReadGoalWorkRequest,
) -> Result<Response<Body>, ScratchError> {
    if let Err(error) = validate_request_id(&request.client_request_id) {
        return Ok(command_error_response(
            StatusCode::BAD_REQUEST,
            "invalid_command",
            error,
        ));
    }
    let caller = crate::coordination::scope::operator_caller(app)
        .await
        .map_err(|_| {
            ScratchError::new(
                StatusCode::FORBIDDEN,
                "No authorized project is available".into(),
            )
        })?;
    match super::goal_retention::read_saved_receiver_goal(app, chat_id, &caller.source_root).await {
        Ok(Some((custody, goal))) => Ok(json_command_response(
            StatusCode::OK,
            serde_json::json!({
                "status": "read_only", "custody": custody, "goal": goal,
                "client_request_id": request.client_request_id,
            }),
        )),
        Ok(None) => Ok(json_command_response(
            StatusCode::OK,
            serde_json::json!({
                "status": "no_adopted_goal", "client_request_id": request.client_request_id,
            }),
        )),
        Err(error) => Ok(command_error_response(
            StatusCode::CONFLICT,
            "goal_readback_refused",
            error,
        )),
    }
}

pub async fn handle_v1_chat_command_http(
    State(app): State<AppState>,
    Path(chat_id): Path<String>,
    headers: axum::http::HeaderMap,
    body_bytes: Bytes,
) -> Result<Response<Body>, ScratchError> {
    Box::pin(dispatch_chat_command(
        app,
        chat_id,
        Some(&headers),
        body_bytes,
    ))
    .await
}

pub async fn handle_v1_chat_command(
    State(app): State<AppState>,
    Path(chat_id): Path<String>,
    body_bytes: Bytes,
) -> Result<Response<Body>, ScratchError> {
    Box::pin(dispatch_chat_command(app, chat_id, None, body_bytes)).await
}

async fn dispatch_chat_command(
    app: AppState,
    chat_id: String,
    headers: Option<&axum::http::HeaderMap>,
    body_bytes: Bytes,
) -> Result<Response<Body>, ScratchError> {
    let accepted_at = std::time::Instant::now();
    validate_trajectory_id(&chat_id)?;

    let kind = command_kind(&body_bytes);
    if kind.as_deref() == Some("recover_worker_custody") {
        return Box::pin(handle_worker_custody_recovery(app, chat_id, body_bytes)).await;
    }
    match kind {
        Some(kind) if refact_chat_api::send::is_typed_command_type(&kind) => {
            let command = match serde_json::from_slice::<refact_chat_api::TypedCommand>(&body_bytes)
            {
                Ok(command) => command,
                Err(error) => {
                    return Ok(command_error_response(
                        StatusCode::BAD_REQUEST,
                        "invalid_command",
                        format!("Invalid {kind} command: {error}"),
                    ));
                }
            };
            if matches!(
                command,
                refact_chat_api::TypedCommand::AdoptGoalWork(_)
                    | refact_chat_api::TypedCommand::ReadGoalWork(_)
            ) {
                let empty = axum::http::HeaderMap::new();
                if let Err(error) = crate::daemon_auth::authorize(&app, headers.unwrap_or(&empty)) {
                    return Ok(command_error_response(
                        StatusCode::UNAUTHORIZED,
                        error.code,
                        error.message,
                    ));
                }
            }
            return match command {
                refact_chat_api::TypedCommand::UserMessage(send) => {
                    Box::pin(admit_send(app, chat_id, send, accepted_at)).await
                }
                refact_chat_api::TypedCommand::SetParamsVersioned(request) => {
                    Box::pin(handle_versioned_settings_command(app, chat_id, request)).await
                }
                refact_chat_api::TypedCommand::ResolveDraftSettings(request) => {
                    if let Err(error) = validate_request_id(&request.client_request_id) {
                        return Ok(command_error_response(
                            StatusCode::BAD_REQUEST,
                            "invalid_command",
                            error,
                        ));
                    }
                    if app.runtime.shutdown_flag.load(Ordering::Acquire) {
                        return Ok(engine_stopping_response());
                    }
                    Ok(
                        match Box::pin(super::draft_settings::resolve(&app, &chat_id, request))
                            .await
                        {
                            Ok(payload) => json_command_response(StatusCode::OK, payload),
                            Err(error) => {
                                let (status, code, detail) = error.wire();
                                command_error_response(status, code, detail)
                            }
                        },
                    )
                }
                refact_chat_api::TypedCommand::OpenChat(request) => {
                    Box::pin(handle_open_chat(app, chat_id, request)).await
                }
                refact_chat_api::TypedCommand::AdoptGoalWork(request) => {
                    Box::pin(handle_adopt_goal_work(&app, &chat_id, request)).await
                }
                refact_chat_api::TypedCommand::ReadGoalWork(request) => {
                    Box::pin(handle_read_goal_work(&app, &chat_id, request)).await
                }
            };
        }
        _ => {}
    }

    let mut request: CommandRequest = match serde_json::from_slice(&body_bytes) {
        Ok(request) => request,
        Err(error) => {
            return Err(ScratchError::new(
                StatusCode::BAD_REQUEST,
                format!("Invalid JSON: {error}"),
            ));
        }
    };
    strip_client_agent_routes(&mut request.command);
    super::author::admit(&mut request, super::author::current());
    if matches!(request.command, ChatCommand::PatchMessages { .. }) {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            "patch_messages is queued only by chat.patch of a python script in that chat".into(),
        ));
    }
    if matches!(
        request.command,
        ChatCommand::AnswerQuestions { .. } | ChatCommand::SubmitQuestionResponse { .. }
    ) {
        if let Err(error) = validate_request_id(&request.client_request_id) {
            return Ok(command_error_response(
                StatusCode::BAD_REQUEST,
                "invalid_command",
                error,
            ));
        }
    }

    if let ChatCommand::GoalControl {
        action,
        work: Some(work),
    } = &request.command
    {
        let empty = axum::http::HeaderMap::new();
        if let Err(error) = crate::daemon_auth::authorize(&app, headers.unwrap_or(&empty)) {
            return Ok(command_error_response(
                StatusCode::UNAUTHORIZED,
                error.code,
                error.message,
            ));
        }
        if request.priority
            || request.supervision_guard.is_some()
            || request.native_approval_guard.is_some()
        {
            return Ok(command_error_response(
                StatusCode::BAD_REQUEST,
                "invalid_command",
                "A revision-checked goal stop does not accept queue or approval overrides".into(),
            ));
        }
        if let Err(error) = validate_request_id(&request.client_request_id) {
            return Ok(command_error_response(
                StatusCode::BAD_REQUEST,
                "invalid_command",
                error,
            ));
        }
        let stop = action.trim().eq_ignore_ascii_case("stop");
        if !stop && !action.trim().eq_ignore_ascii_case("resume") {
            return Ok(command_error_response(
                StatusCode::CONFLICT,
                "goal_control_unavailable",
                "Adopted work supports stop and resume".into(),
            ));
        }
        let (key, revision) = match super::goal_retention::goal_work_target(
            &work.work_id,
            work.custody_revision,
            work.state_revision,
        ) {
            Ok(target) => target,
            Err(error) => {
                return Ok(command_error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_goal_reference",
                    error,
                ))
            }
        };
        if app.gcx.shutdown.is_cancelled() || app.runtime.shutdown_flag.load(Ordering::Acquire) {
            return Ok(engine_stopping_response());
        }
        let caller = crate::coordination::scope::operator_caller(&app)
            .await
            .map_err(|_| {
                ScratchError::new(
                    StatusCode::FORBIDDEN,
                    "No authorized project is available".into(),
                )
            })?;
        if !stop {
            let receiver = app.chat.sessions.read().await.get(&chat_id).cloned();
            let Some(receiver) = receiver else {
                return Ok(command_error_response(
                    StatusCode::CONFLICT,
                    "receiver_not_open",
                    "Open the receiver before resuming adopted work".into(),
                ));
            };
            let current = receiver.lock().await.project_goal_custody.clone();
            if !current.as_ref().is_some_and(|custody| custody.key == key) {
                return Ok(command_error_response(
                    StatusCode::CONFLICT,
                    "goal_resume_refused",
                    "This chat does not control that goal work; reload the goal by exact work key"
                        .into(),
                ));
            }
            return Ok(
                match Box::pin(super::goal_retention::resume_saved_receiver_goal(
                    &app,
                    &receiver,
                    &caller.source_root,
                    Some((key, revision)),
                ))
                .await
                {
                    Ok(receipt) => json_command_response(StatusCode::OK, receipt),
                    Err(error) => {
                        command_error_response(StatusCode::CONFLICT, "goal_resume_refused", error)
                    }
                },
            );
        }
        return Ok(
            match Box::pin(super::goal_retention::stop_saved_receiver_goal(
                &app,
                &chat_id,
                &caller.source_root,
                None,
                key,
                revision,
            ))
            .await
            {
                Ok(receipt) => json_command_response(StatusCode::OK, serde_json::json!(receipt)),
                Err(error) => {
                    command_error_response(StatusCode::CONFLICT, "goal_stop_refused", error)
                }
            },
        );
    }

    let goal_policy = if matches!(
        &request.command,
        ChatCommand::SetGoal { .. } | ChatCommand::UpdateGoal { .. }
    ) {
        Some(super::verify_cmd::VerifyCommandPolicy::load(app.gcx.clone()).await)
    } else {
        None
    };
    let sessions = app.chat.sessions.clone();
    let is_stop = matches!(request.command, ChatCommand::Abort {});
    let live_stop = if is_stop {
        super::session_runtime::lock_live_session_for_stop(&sessions, &chat_id, &app.gcx.shutdown)
            .await?
    } else {
        None
    };
    // Read before the session lock (the store is never read under it); the queue re-checks
    // under the history guard right before it changes anything.
    let anchor_locks = match super::collaboration::history::HistoryEdit::of(&request.command) {
        Some(_) => Some(super::collaboration::history::locked_ids(&app, &chat_id).await),
        None => None,
    };
    let attachment_error = match &request.command {
        ChatCommand::RetryFromIndex {
            attachments, ..
        }
        | ChatCommand::UpdateMessage {
            attachments, ..
        } => super::attachments::verify(&app, &chat_id, attachments)
            .await
            .err(),
        _ => None,
    };
    let (session_arc, mut session, _app_workspace_lease) = match live_stop {
        Some((session_arc, session)) => (session_arc, session, None),
        None => {
            let session_arc =
                match get_or_create_session_with_trajectory(app.clone(), &sessions, &chat_id).await
                {
                    Ok(session) => session,
                    Err(error) if error.is_worker_custody_error() => {
                        return Ok(worker_custody_response(&chat_id, error))
                    }
                    Err(error) => return Err(error.into()),
                };
            let lease = if matches!(request.command, ChatCommand::SetAppWorkspace { .. }) {
                Some(
                    super::app_workspace::AppWorkspaceMutationLease::acquire(session_arc.clone())
                        .await,
                )
            } else {
                None
            };
            let session = session_arc.clone().lock_owned().await;
            (session_arc, session, lease)
        }
    };
    if let Err(error) = super::session_runtime::lock_live_worker_open(&app, &mut session).await {
        return if error.is_worker_custody_error() {
            Ok(worker_custody_response(&chat_id, error))
        } else {
            Err(error.into())
        };
    }
    spawn_pending_background_agent_flush(app.clone(), chat_id.clone());
    if is_stop && session.closed {
        return Err(super::session_runtime::SessionOpenError::Closed.into());
    }
    let _native_mutation =
        super::session::NativeMutationGuard::enter_locked(&session_arc, &mut session)
            .map_err(|error| ScratchError::new(StatusCode::CONFLICT, error))?;

    if let Some(error) =
        crate::chat::companion::command_rejection(&session.thread, &request.command)
    {
        let error = error.to_string();
        super::queue::reject_guard(&mut session, &request.client_request_id, error.clone());
        return Err(ScratchError::new(StatusCode::FORBIDDEN, error));
    }

    let guarded_retry = super::queue::is_guarded_retry(&request.command);
    if session.has_seen_request(&request.client_request_id) {
        if !guarded_retry {
            session.emit(ChatEvent::Ack {
                client_request_id: request.client_request_id.clone(),
                accepted: true,
                result: Some(serde_json::json!({"duplicate": true})),
            });
        }
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "application/json")
            .body(Body::from(r#"{"status":"duplicate"}"#))
            .unwrap());
    }

    if let ChatCommand::BranchFromChat {
        member_owner, ..
    } = &mut request.command
    {
        if crate::http::multiuser::current_member() {
            let owner = super::session_runtime::new_chat_owner().ok_or_else(|| {
                ScratchError::new(StatusCode::FORBIDDEN, "Missing branch owner".into())
            })?;
            if !super::queue::command_handlers::fresh_branch_target(&session, &owner, None) {
                return Ok(command_error_response(
                    StatusCode::CONFLICT,
                    "branch_target_in_use",
                    "Choose a new chat as the branch destination".into(),
                ));
            }
            *member_owner = Some(owner);
        }
    }

    if guarded_retry {
        let conflict = if !session.command_queue.is_empty()
            || session.commands_taken > usize::from(session.goal_wake_awaiting_preparation)
            || !session.turn_finished()
            || super::queue::guarded_retry_blocked_at_dispatch(&session)
        {
            Some(("busy", super::queue::RETRY_BUSY.to_string()))
        } else {
            super::queue::validate_retry_guard(&session, &request.command)
                .err()
                .map(|error| ("stale_retry", error))
        };
        if let Some((code, error)) = conflict {
            super::queue::reject_guard(&mut session, &request.client_request_id, error.clone());
            return Ok(command_error_response(StatusCode::CONFLICT, code, error));
        }
    }

    if let (Some(Ok(locked)), Some(edit)) = (
        &anchor_locks,
        super::collaboration::history::HistoryEdit::of(&request.command),
    ) {
        if let Err(conflict) = super::collaboration::history::check_edit(
            &session.messages,
            &session.thread,
            &edit,
            locked,
        ) {
            super::queue::reject_locked_message(
                &mut session,
                &request.client_request_id,
                &conflict,
            );
            return Ok(json_command_response(
                StatusCode::CONFLICT,
                conflict.to_json(),
            ));
        }
    }

    if let Err(error) = super::queue::prepare_guarded_command(&mut session, &request) {
        super::queue::reject_guard(&mut session, &request.client_request_id, error.clone());
        return Err(ScratchError::new(StatusCode::CONFLICT, error));
    }

    if let Some(policy) = &goal_policy {
        let validation = match &request.command {
            ChatCommand::SetGoal {
                criteria, ..
            } => super::evidence::validate_goal_verify_commands(
                criteria.as_deref().unwrap_or_default(),
                policy,
            ),
            _ => Ok(()),
        };
        if let Err(error) = validation {
            super::queue::reject_guard(&mut session, &request.client_request_id, error.clone());
            return Ok(command_error_response(
                StatusCode::BAD_REQUEST,
                "bad_request",
                error,
            ));
        }
    }

    let approval_response = match &request.command {
        ChatCommand::AnswerQuestions {
            tool_call_id,
            answers,
            asked_at_ms,
        } => Some((tool_call_id, answers.clone(), *asked_at_ms, None)),
        ChatCommand::SubmitQuestionResponse {
            tool_call_id,
            asked_at_ms,
            response,
        } => Some((
            tool_call_id,
            Vec::new(),
            Some(*asked_at_ms),
            Some(response.clone()),
        )),
        _ => None,
    };
    if let Some((tool_call_id, answers, asked_at_ms, response)) = approval_response {
        if crate::agents::approval::is_user_approval(tool_call_id) {
            if request.supervision_guard.is_some()
                || request
                    .client_request_id
                    .starts_with(super::delivery::VOICE_ANSWER_PREFIX)
            {
                return Err(ScratchError::new(
                    StatusCode::FORBIDDEN,
                    "command approval requires an explicit user response".into(),
                ));
            }
            drop(session);
            let result = crate::agents::approval::apply_user_answer(
                &app,
                &session_arc,
                tool_call_id,
                answers,
                asked_at_ms,
                &request.client_request_id,
                response,
            )
            .await;
            let mut session = session_arc.lock().await;
            let accepted = result.is_ok();
            crate::chat::decision_receipts::transition(
                &mut session,
                &request.client_request_id,
                if accepted { "applied" } else { "unknown" },
                (!accepted).then(|| {
                    "Original command approval policy did not acknowledge application".into()
                }),
            );
            let payload = match result {
                Ok(()) => serde_json::json!({"applied":true}),
                Err(error) => serde_json::json!({"error":error}),
            };
            if accepted {
                session.remember_accepted_request(&request.client_request_id);
            }
            session.emit(ChatEvent::Ack {
                client_request_id: request.client_request_id,
                accepted,
                result: Some(payload.clone()),
            });
            return Ok(Response::builder()
                .status(if accepted {
                    StatusCode::OK
                } else {
                    StatusCode::BAD_REQUEST
                })
                .header("Content-Type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap());
        }
    }

    // Delivery edits must bypass the command processor: it awaits the running
    // turn, precisely when a user needs to reprioritize or cancel a delivery.
    if matches!(
        &request.command,
        ChatCommand::DeliverMessages { .. } | ChatCommand::UpdatePendingDelivery { .. }
    ) {
        drop(session);
        let result = match request.command {
            ChatCommand::DeliverMessages {
                delivery,
            } => super::delivery::deliver_to_chat(app.clone(), &chat_id, delivery)
                .await
                .map(|outcome| serde_json::json!({"delivery_outcome": outcome})),
            ChatCommand::UpdatePendingDelivery {
                delivery_id,
                push,
                cancel,
            } => super::delivery::update_pending_delivery_in_chat(
                app.clone(),
                &chat_id,
                &delivery_id,
                push,
                cancel,
            )
            .await
            .map(|()| serde_json::json!({"updated": true})),
            _ => unreachable!(),
        };
        let mut session = session_arc.lock().await;
        if result.is_ok() {
            session.remember_accepted_request(&request.client_request_id);
        }
        let accepted = result.is_ok();
        let payload = result.unwrap_or_else(|error| serde_json::json!({"error": error}));
        session.emit(ChatEvent::Ack {
            client_request_id: request.client_request_id,
            accepted,
            result: Some(payload.clone()),
        });
        return Ok(Response::builder()
            .status(if accepted {
                StatusCode::OK
            } else {
                StatusCode::BAD_REQUEST
            })
            .header("Content-Type", "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap());
    }

    if let ChatCommand::RecoveryRetryNow {
        ref run_id,
        expected_revision,
    } = request.command
    {
        let accepted = session.runtime.recovery.as_ref().is_some_and(|r| {
            r.run_id == *run_id
                && r.revision == expected_revision
                && r.state == refact_core::recovery::RecoveryState::Waiting
                && (r.manual
                    || session
                        .goal
                        .as_ref()
                        .is_none_or(|goal| goal.active && goal.status == GoalStatus::Active))
        });
        if accepted {
            if let Some(mut record) = session.runtime.recovery.clone() {
                record.revision = record.revision.saturating_add(1);
                record.next_retry_at_ms = Some(super::recovery::now_ms());
                session.update_recovery(Some(record));
            }
            session.remember_accepted_request(&request.client_request_id);
            session.recovery_notify.notify_one();
        }
        session.emit(ChatEvent::Ack {
            client_request_id: request.client_request_id,
            accepted,
            result: None,
        });
        return Ok(Response::builder()
            .status(if accepted {
                StatusCode::OK
            } else {
                StatusCode::CONFLICT
            })
            .header("Content-Type", "application/json")
            .body(Body::from(
                serde_json::json!({"accepted": accepted}).to_string(),
            ))
            .unwrap());
    }

    if let ChatCommand::GoalControl {
        action, ..
    } = &request.command
    {
        if let Err(error) = super::queue::validate_goal_control(&session, action) {
            super::queue::reject_guard(&mut session, &request.client_request_id, error.clone());
            return Err(ScratchError::new(StatusCode::BAD_REQUEST, error));
        }
    }

    if matches!(&request.command, ChatCommand::GoalControl { action, .. } if matches!(action.trim().to_ascii_lowercase().as_str(), "pause" | "stop" | "clear"))
    {
        cancel_recovery_for_goal_stop(&mut session);
    }

    if matches!(
        request.command,
        ChatCommand::PythonApprovalDecision { .. } | ChatCommand::PythonRunControl { .. }
    ) {
        drop(session);
        let result = match &request.command {
            ChatCommand::PythonApprovalDecision {
                request_id,
                decision,
            } => {
                app.python_tool
                    .approvals
                    .decide(&app, &chat_id, request_id, *decision)
                    .await
            }
            ChatCommand::PythonRunControl {
                tool_call_id, ..
            } => app.python_tool.stop_run(&chat_id, tool_call_id),
            _ => unreachable!(),
        };
        let mut session = session_arc.lock().await;
        let accepted = result.is_ok();
        let payload = match result {
            Ok(()) => serde_json::json!({"status":"ok"}),
            Err(error) => serde_json::json!({"error":error}),
        };
        if accepted {
            session.remember_accepted_request(&request.client_request_id);
        }
        session.emit(ChatEvent::Ack {
            client_request_id: request.client_request_id,
            accepted,
            result: Some(payload.clone()),
        });
        return Ok(Response::builder()
            .status(if accepted {
                StatusCode::OK
            } else {
                StatusCode::BAD_REQUEST
            })
            .header("Content-Type", "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap());
    }

    if is_stop {
        let should_save_trajectory = abort_chat_locked(&mut session, &request.client_request_id);
        // The registry stops under the chat's lock: a feed wake waiting on it is refused.
        let stopped = crate::feeds::delivery::stop_task(&app, &mut session);
        drop(session);
        crate::feeds::delivery::finish_stop_task(&app, stopped).await;
        if should_save_trajectory {
            super::trajectories::maybe_save_trajectory_background(app.clone(), session_arc.clone());
        }
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "application/json")
            .body(Body::from(r#"{"status":"aborted"}"#))
            .unwrap());
    }

    if let ChatCommand::SetAppWorkspace {
        expected_revision,
        ref workspace,
    } = request.command
    {
        let result = super::app_workspace::apply_set_app_workspace_locked(
            &mut session,
            expected_revision,
            workspace.clone(),
        );
        let (status, payload) = match &result {
            Ok(stored) => {
                session.remember_accepted_request(&request.client_request_id);
                (
                    StatusCode::OK,
                    serde_json::json!({"revision": stored.revision, "app_workspace": stored}),
                )
            }
            Err(
                error @ refact_chat_api::AppWorkspaceSetError::Conflict {
                    ..
                },
            ) => (StatusCode::CONFLICT, error.to_json()),
            Err(error) => (StatusCode::BAD_REQUEST, error.to_json()),
        };
        session.emit(ChatEvent::Ack {
            client_request_id: request.client_request_id,
            accepted: result.is_ok(),
            result: Some(payload.clone()),
        });
        drop(session);
        if result.is_ok() {
            super::trajectories::maybe_save_trajectory_background(app.clone(), session_arc.clone());
        }
        return Ok(Response::builder()
            .status(status)
            .header("Content-Type", "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap());
    }

    if let ChatCommand::SetParams {
        ref patch,
    } = request.command
    {
        let ordinary = super::versioned_settings::ordinary_fields_in(patch);
        if !ordinary.is_empty() {
            let payload = serde_json::json!({
                "code": "ordinary_settings_require_versioned_patch",
                "error": "Ordinary chat settings must be changed with set_params_versioned",
                "fields": ordinary,
            });
            session.emit(ChatEvent::Ack {
                client_request_id: request.client_request_id,
                accepted: false,
                result: Some(payload.clone()),
            });
            return Ok(json_command_response(StatusCode::BAD_REQUEST, payload));
        }
        if let Err(error) = super::recovery::validate_policy_patch(patch) {
            session.emit(ChatEvent::Ack {
                client_request_id: request.client_request_id,
                accepted: false,
                result: Some(serde_json::json!({"error": error})),
            });
            return Ok(Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .header("Content-Type", "application/json")
                .body(Body::from(serde_json::json!({"error": error}).to_string()))
                .unwrap());
        }
        if !patch.is_object() {
            let error = "SetParams patch must be an object".to_string();
            session.emit(ChatEvent::Ack {
                client_request_id: request.client_request_id,
                accepted: false,
                result: Some(serde_json::json!({"error": error.clone()})),
            });
            return Ok(command_error_response(
                StatusCode::BAD_REQUEST,
                "bad_request",
                error,
            ));
        }
        let scope_patch = super::worktree_lifecycle::is_scope_patch(patch);
        drop(session);
        let _scope_transition = if scope_patch {
            Some(super::worktree_lifecycle::transition_lock(&session_arc).await)
        } else {
            None
        };
        let thread_before = session_arc.lock().await.thread.clone();
        if let Err(error) =
            super::queue::check_worktree_setparams_authority(&app, &chat_id, &thread_before, patch)
                .await
        {
            let mut session = session_arc.lock().await;
            session.emit(ChatEvent::Ack {
                client_request_id: request.client_request_id,
                accepted: false,
                result: Some(serde_json::json!({"error": error.clone()})),
            });
            return Ok(command_error_response(
                StatusCode::BAD_REQUEST,
                "bad_request",
                error,
            ));
        }
        let mut session = session_arc.lock().await;
        if super::worktree_lifecycle::changes_attachment(&session.thread, patch) {
            if let Err(error) = super::worktree_lifecycle::check_idle_attachment(&session) {
                super::queue::reject_guard(&mut session, &request.client_request_id, error.clone());
                return Ok(command_error_response(StatusCode::CONFLICT, "busy", error));
            }
        }
        let thread_before = session.thread.clone();
        drop(session);
        let worktree_update =
            match resolve_worktree_setparams_update(app.clone(), &chat_id, &thread_before, patch)
                .await
            {
                Ok(update) => update,
                Err(e) => {
                    let mut session = session_arc.lock().await;
                    session.emit(ChatEvent::Ack {
                        client_request_id: request.client_request_id,
                        accepted: false,
                        result: Some(serde_json::json!({"error": e.clone()})),
                    });
                    return Ok(command_error_response(
                        StatusCode::BAD_REQUEST,
                        "bad_request",
                        e,
                    ));
                }
            };
        let mut session = session_arc.lock().await;
        if scope_patch {
            if let Err(error) =
                super::worktree_lifecycle::check_unchanged_attachment(&session, &thread_before)
            {
                super::queue::reject_guard(&mut session, &request.client_request_id, error.clone());
                return Ok(command_error_response(
                    StatusCode::CONFLICT,
                    "scope_changed",
                    error,
                ));
            }
        }
        if super::worktree_lifecycle::changes_attachment(&session.thread, patch) {
            if let Err(error) = super::worktree_lifecycle::check_idle_attachment(&session) {
                super::queue::reject_guard(&mut session, &request.client_request_id, error.clone());
                return Ok(command_error_response(
                    StatusCode::CONFLICT,
                    "scope_changed",
                    error,
                ));
            }
        }
        let old_model = session.thread.model.clone();
        let old_mode = session.thread.mode.clone();
        let old_worktree = session.thread.worktree.clone();
        let (mut changed, sanitized_patch) =
            super::queue::apply_live_setparams_patch(&mut session, patch);
        let worktree_message = worktree_update
            .as_ref()
            .filter(|update| update.changed)
            .map(|update| match update.worktree.as_ref() {
                Some(worktree) => worktree_activation_message(worktree),
                None => worktree_disabled_message(update.previous_worktree.as_ref()),
            });
        if let Some(update) = worktree_update.clone() {
            session.thread.worktree = update.worktree;
            changed |= update.changed;
        }
        let mode_changed = session.thread.mode != old_mode;
        let refresh_code_mode = mode_changed
            || session.thread.model != old_model
            || session.thread.worktree != old_worktree;
        let title_in_patch = patch.get("title").and_then(|v| v.as_str());
        let is_gen_in_patch = patch.get("is_title_generated").and_then(|v| v.as_bool());
        if let Some(title) = title_in_patch {
            let is_generated = is_gen_in_patch.unwrap_or(false);
            session.set_title(title.to_string(), is_generated);
        } else if let Some(is_gen) = is_gen_in_patch {
            if session.thread.is_title_generated != is_gen {
                session.thread.is_title_generated = is_gen;
                let title = session.thread.title.clone();
                session.set_title(title, is_gen);
            }
        }

        let mut patch_for_chat_sse = sanitized_patch;
        if let Some(obj) = patch_for_chat_sse.as_object_mut() {
            obj.remove("title");
            obj.remove("is_title_generated");
            if let Some(update) = worktree_update {
                obj.insert("worktree".to_string(), update.sse_value);
            }
        }
        instant_settings::publish_locked(&mut session, patch_for_chat_sse, changed);
        if let Some(message) = worktree_message {
            session.add_message(message);
        }
        instant_settings::ack_locked(&mut session, request.client_request_id);
        let revision = session.settings_revision();
        drop(session);
        if refresh_code_mode {
            super::generation::refresh_code_mode_status(&app, &session_arc).await;
        }
        if changed {
            super::trajectories::maybe_save_trajectory_background(app.clone(), session_arc.clone());
        }
        return Ok(set_params_applied_response(revision));
    }

    let validation_error = match &request.command {
        ChatCommand::RetryFromIndex {
            content,
            attachments,
            ..
        } => validate_content_with_attachments(content, attachments).err(),
        ChatCommand::UpdateMessage {
            content,
            attachments,
            ..
        } => validate_content_with_attachments(content, attachments).err(),
        _ => None,
    };

    if let Some(error) = validation_error.or(attachment_error) {
        return Ok(invalid_content_response(
            &mut session,
            request.client_request_id,
            error,
        ));
    }

    if let ChatCommand::ToolDecisions {
        expected_pause_id: Some(expected),
        ..
    } = &request.command
    {
        if session.runtime.pause_id.as_ref() != Some(expected) {
            let payload = serde_json::json!({
                "code": "pause_changed",
                "error": "Another confirmation is asking now, or none is. Nothing was decided.",
            });
            session.emit(ChatEvent::Ack {
                client_request_id: request.client_request_id,
                accepted: false,
                result: Some(payload.clone()),
            });
            return Ok(json_command_response(StatusCode::CONFLICT, payload));
        }
    }

    let goal_advisory = if matches!(&request.command, ChatCommand::UpdateGoal { .. }) {
        goal_policy
            .as_ref()
            .map(|policy| super::evidence::unverifiable_goal_criteria(&session, policy))
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let client_request_id_for_ack = request.client_request_id.clone();
    let enqueue_outcome = session.enqueue_accepted_command(request);
    if enqueue_outcome == EnqueueCommandOutcome::Rejected {
        return Ok(Response::builder()
            .status(StatusCode::CONFLICT)
            .header("Content-Type", "application/json")
            .body(Body::from(r#"{"status":"authority_changed","error":"Refresh native state before responding"}"#))
            .unwrap());
    }
    if enqueue_outcome == EnqueueCommandOutcome::Full {
        return Ok(queue_full_response(&mut session, client_request_id_for_ack));
    }

    for advisory in goal_advisory {
        tracing::info!(%chat_id, %advisory, "UpdateGoal accepted with advisory");
    }
    session.remember_accepted_request(&client_request_id_for_ack);
    if !guarded_retry {
        session.emit(ChatEvent::Ack {
            client_request_id: client_request_id_for_ack,
            accepted: true,
            result: Some(serde_json::json!({"queued": true})),
        });
    }

    let queue_notify = session.queue_notify.clone();
    let processor_running = session.queue_processor_running.clone();
    drop(session);

    if !processor_running.swap(true, Ordering::SeqCst) {
        tokio::spawn(process_command_queue(
            app.clone(),
            session_arc,
            processor_running,
        ));
    } else {
        queue_notify.notify_one();
    }

    Ok(Response::builder()
        .status(StatusCode::ACCEPTED)
        .header("Content-Type", "application/json")
        .body(Body::from(r#"{"status":"accepted"}"#))
        .unwrap())
}

fn invalid_content_response(
    session: &mut ChatSession,
    client_request_id: String,
    error: String,
) -> Response<Body> {
    session.emit(ChatEvent::Ack {
        client_request_id,
        accepted: false,
        result: Some(serde_json::json!({"error": error})),
    });
    json_command_response(
        StatusCode::BAD_REQUEST,
        serde_json::json!({"status":"invalid_content", "error":error}),
    )
}

fn queue_full_response(session: &mut ChatSession, client_request_id: String) -> Response<Body> {
    session.emit(ChatEvent::Ack {
        client_request_id,
        accepted: false,
        result: Some(serde_json::json!({"error": "queue full"})),
    });
    json_command_response(
        StatusCode::TOO_MANY_REQUESTS,
        serde_json::json!({"status":"queue_full"}),
    )
}

fn json_command_response(status: StatusCode, payload: serde_json::Value) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("Content-Type", "application/json")
        .body(Body::from(payload.to_string()))
        .unwrap()
}

fn set_params_applied_response(
    revision: refact_chat_api::versioned_settings::SettingsRevision,
) -> Response<Body> {
    json_command_response(
        StatusCode::OK,
        serde_json::json!({"status":"applied", "settings_revision":revision}),
    )
}

fn invalid_patch_status(
    error: super::versioned_settings::PatchError,
) -> (StatusCode, &'static str) {
    use super::versioned_settings::PatchError;
    match error {
        PatchError::DisallowedField => (StatusCode::FORBIDDEN, "settings_field_not_allowed"),
        _ => (StatusCode::BAD_REQUEST, "invalid_settings_patch"),
    }
}

fn invalid_patch_response(error: super::versioned_settings::PatchError) -> Response<Body> {
    let (status, code) = invalid_patch_status(error);
    command_error_response(status, code, "Invalid versioned settings patch".into())
}

fn engine_stopping_response() -> Response<Body> {
    command_error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        "engine_stopping",
        "Engine is stopping".into(),
    )
}

fn validate_request_id(id: &str) -> Result<(), String> {
    refact_chat_api::validate_client_message_id(Some(id))
        .map_err(|_| "client_request_id must contain 1..256 characters".to_string())?;
    if id.chars().any(char::is_control) {
        return Err("client_request_id must not contain control characters".into());
    }
    Ok(())
}

fn validate_send_request(send: &refact_chat_api::SendRequest) -> Result<(), String> {
    validate_request_id(&send.client_request_id)?;
    validate_content_with_attachments(&send.content, &send.attachments)?;
    validate_context_files(&send.context_files)?;
    refact_chat_api::validate_client_message_id(send.client_message_id.as_deref())?;
    if send
        .app_context_ids
        .iter()
        .any(|id| validate_request_id(id).is_err())
    {
        return Err("app_context_ids must be valid identifiers".into());
    }
    Ok(())
}

fn canonical_json(value: &serde_json::Value, out: &mut Vec<u8>) {
    match value {
        serde_json::Value::Object(fields) => {
            let mut keys: Vec<_> = fields.keys().collect();
            keys.sort();
            out.push(b'{');
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                canonical_json(&serde_json::Value::String(key.clone()), out);
                out.push(b':');
                canonical_json(&fields[key], out);
            }
            out.push(b'}');
        }
        serde_json::Value::Array(items) => {
            out.push(b'[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                canonical_json(item, out);
            }
            out.push(b']');
        }
        scalar => out.extend_from_slice(scalar.to_string().as_bytes()),
    }
}

/// Identity of the complete admitted input, independent of JSON key order.
fn send_digest(
    send: &refact_chat_api::SendRequest,
    author: Option<&refact_chat_api::MessageAuthor>,
) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut value = serde_json::to_value(send).unwrap_or_default();
    if let Some(fields) = value.as_object_mut() {
        fields.remove("client_request_id");
        if let Some(author) = author {
            fields.insert("author_id".into(), serde_json::json!(author.id));
        }
        fields.insert("priority".into(), serde_json::json!(send.priority));
        fields.insert(
            "suppress_auto_enrichment".into(),
            serde_json::json!(send.suppress_auto_enrichment),
        );
    }
    let mut bytes = Vec::new();
    canonical_json(&value, &mut bytes);
    Sha256::digest(&bytes).into()
}

fn queued_send_request(
    send: &refact_chat_api::SendRequest,
    author: Option<refact_chat_api::MessageAuthor>,
) -> CommandRequest {
    CommandRequest {
        author,
        native_approval_guard: None,
        supervision_guard: None,
        client_request_id: send.client_request_id.clone(),
        priority: send.priority,
        command: ChatCommand::UserMessage {
            content: send.content.clone(),
            attachments: send.attachments.clone(),
            context_files: send.context_files.clone(),
            suppress_auto_enrichment: send.suppress_auto_enrichment,
            client_message_id: send.client_message_id.clone(),
            app_context_ids: send.app_context_ids.clone(),
        },
    }
}

fn duplicate_send(
    session: &mut ChatSession,
    request_id: &str,
    row: refact_chat_history::trajectory_snapshot::SnapshotSendReceipt,
) -> Response<Body> {
    use refact_chat_history::trajectory_snapshot::SendReceiptDisposition;
    if !matches!(
        row.disposition,
        SendReceiptDisposition::Rejected | SendReceiptDisposition::OutcomeUnknown
    ) {
        session.emit(ChatEvent::Ack {
            client_request_id: request_id.to_owned(),
            accepted: true,
            result: Some(serde_json::json!({"duplicate":true})),
        });
    }
    json_command_response(
        StatusCode::OK,
        serde_json::json!({
            "status": "duplicate",
            "client_request_id": request_id,
            "disposition": row.disposition,
        }),
    )
}

fn send_id_conflict(request_id: &str) -> Response<Body> {
    send_error_response(
        request_id,
        StatusCode::CONFLICT,
        "request_id_conflict",
        "This client_request_id was already used for different or unverifiable input".into(),
    )
}

enum RepeatedSend {
    Duplicate(refact_chat_history::trajectory_snapshot::SnapshotSendReceipt),
    Conflict,
}

fn repeated_send(
    session: &ChatSession,
    request_id: &str,
    digest: &[u8; 32],
) -> Option<RepeatedSend> {
    let settings = session.settings.lock().unwrap();
    let ledger = &settings.sends;
    if let Some(row) = ledger.receipt(request_id) {
        return Some(
            if ledger
                .digest(request_id)
                .is_some_and(|(admitted, _)| &admitted == digest)
            {
                RepeatedSend::Duplicate(row.clone())
            } else {
                RepeatedSend::Conflict
            },
        );
    }
    session
        .has_seen_request(request_id)
        .then_some(RepeatedSend::Conflict)
}

/// Rejects a Send that reached the session; no queue entry, pin or settings change exists.
fn reject_send(
    session: &mut ChatSession,
    request_id: &str,
    status: StatusCode,
    mut payload: serde_json::Value,
) -> Response<Body> {
    with_request_id(&mut payload, request_id);
    session.emit(ChatEvent::Ack {
        client_request_id: request_id.to_owned(),
        accepted: false,
        result: Some(payload.clone()),
    });
    json_command_response(status, payload)
}

/// Every Send response body carries the submission's correlation id.
fn with_request_id(payload: &mut serde_json::Value, request_id: &str) {
    if let Some(fields) = payload.as_object_mut() {
        fields
            .entry("client_request_id")
            .or_insert_with(|| serde_json::Value::String(request_id.to_owned()));
    }
}

fn send_error_response(
    request_id: &str,
    status: StatusCode,
    code: &str,
    error: String,
) -> Response<Body> {
    json_command_response(
        status,
        serde_json::json!({"code": code, "error": error, "client_request_id": request_id}),
    )
}

fn send_incarnation(
    session: &ChatSession,
) -> refact_chat_api::versioned_settings::SettingsIncarnation {
    session.settings.lock().unwrap().cas.current().incarnation()
}

pub(super) fn send_owner_scope(
    session: &ChatSession,
) -> (
    Option<refact_chat_api::TaskMeta>,
    bool,
    Option<String>,
    Option<String>,
) {
    (
        session.thread.task_meta.clone(),
        session.thread.buddy_meta.is_some(),
        session.thread.root_chat_id.clone(),
        session.thread.link_type.clone(),
    )
}

#[cfg(test)]
tokio::task_local! {
    pub(super) static SEND_BEFORE_FINAL_SESSION_LOCK: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
}

async fn admit_send(
    app: AppState,
    chat_id: String,
    send: refact_chat_api::SendRequest,
    accepted_at: std::time::Instant,
) -> Result<Response<Body>, ScratchError> {
    use serde_json::json;

    let request_id = send.client_request_id.clone();
    if let Err(error) = validate_send_request(&send) {
        return Ok(json_command_response(
            StatusCode::BAD_REQUEST,
            json!({"status":"invalid_content", "code":"invalid_content", "client_request_id":request_id, "error":error}),
        ));
    }
    if app.runtime.shutdown_flag.load(Ordering::Acquire) {
        return Ok(send_error_response(
            &request_id,
            StatusCode::SERVICE_UNAVAILABLE,
            "engine_stopping",
            "Engine is stopping".into(),
        ));
    }
    let request = queued_send_request(&send, super::author::current());
    let digest = send_digest(&send, request.author.as_ref());
    let sessions = app.chat.sessions.clone();
    use super::draft_settings::{DraftAdmission, DraftError};
    use super::session_runtime::{SessionOpenError, open_draft_send_session};
    let draft_error = |error: DraftError| {
        let (status, code, detail) = error.wire();
        send_error_response(&request_id, status, code, detail)
    };
    let session_arc = if let Some(token) = &send.draft_settings_token {
        // Duplicate sends may use the normal durable receipt even if the short-
        // lived preview receipt has expired. Never open a restored chat for a token.
        let existing = sessions.committed_session(&chat_id);
        if let Some(existing) = existing {
            existing
        } else if let Ok(receipt) = app.gcx.draft_settings.get(&chat_id, token) {
            let draft = DraftAdmission {
                receipt,
                digest,
                request_id: request_id.clone(),
            };
            match open_draft_send_session(app.clone(), &chat_id, draft).await {
                Ok(open) => open.session,
                Err(SessionOpenError::DraftStale) => return Ok(draft_error(DraftError::Stale)),
                Err(SessionOpenError::DraftModesUnreadable(reason)) => {
                    return Ok(draft_error(DraftError::ModesUnreadable(reason)));
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            // An insertion can retire the token just before lookup; the exact
            // request may still own the live ledger entry.
            let Some(existing) = sessions.committed_session(&chat_id) else {
                return Ok(draft_error(DraftError::Stale));
            };
            existing
        }
    } else {
        match super::session_runtime::open_ordinary_send_session(app.clone(), &sessions, &chat_id)
            .await
        {
            Ok(session) => session,
            Err(error) if error.is_worker_custody_error() => {
                return Ok(worker_custody_response(&chat_id, error))
            }
            Err(error) => return Err(error.into()),
        }
    };
    use crate::yaml_configs::mode_scope::{ModeScope, ScopeBinding};
    // Fence against custody transfer before any live reload or queued admission.
    let (owner_scope, incarnation, reconcile_pending, needs_admission_scope) = {
        let mut session = session_arc.lock().await;
        match super::session_runtime::lock_live_worker_open(&app, &mut session).await {
            Ok(fence) => drop(fence),
            Err(error) if error.is_worker_custody_error() => {
                return Ok(worker_custody_response(&chat_id, error))
            }
            Err(error) => return Err(error.into()),
        }
        let reconcile_pending = session.external_reload_pending.is_some()
            && repeated_send(&session, &request_id, &digest).is_none();
        (
            send_owner_scope(&session),
            send_incarnation(&session),
            reconcile_pending,
            !ScopeBinding::of(&session).is_bound(),
        )
    };
    let attachment_error = super::attachments::verify(&app, &chat_id, &send.attachments)
        .await
        .err();
    let staged_reload = if reconcile_pending {
        super::trajectories::prepare_own_pending_update(app.gcx.clone(), &session_arc).await
    } else {
        None
    };
    let sealed = crate::agents::seal::seal_reason(&app, &chat_id).await;
    let prospective_scope = needs_admission_scope.then(|| {
        let folders = app
            .gcx
            .documents_state
            .workspace_folders
            .lock()
            .unwrap()
            .clone();
        let scope = ModeScope::for_new_chat_with_folders(&app.gcx, &folders);
        (folders, scope)
    });
    let draft_scope = send.draft_settings_token.as_ref().map(|_| {
        let folders = app
            .gcx
            .documents_state
            .workspace_folders
            .lock()
            .unwrap()
            .clone();
        let publication = crate::client_state::refresh::ScopePublications::capture(&app.gcx);
        let effective = crate::client_state::refresh::effective_fresh_chat_root(&app.gcx, &folders);
        (folders, effective, publication)
    });
    #[cfg(test)]
    if draft_scope.is_some() {
        crate::client_state::refresh::before_scope_commit("admit").await;
    }
    let transition = staged_reload
        .as_ref()
        .and_then(|_| super::worktree_lifecycle::try_transition_lock(&session_arc).ok());
    #[cfg(test)]
    if let Ok((entered, resume)) = SEND_BEFORE_FINAL_SESSION_LOCK.try_with(Clone::clone) {
        entered.notify_one();
        resume.notified().await;
    }
    let mut session = session_arc.clone().lock_owned().await;
    let worker_fence = match super::session_runtime::lock_live_worker_open(&app, &mut session).await
    {
        Ok(fence) => fence,
        Err(error) if error.is_worker_custody_error() => {
            return Ok(worker_custody_response(&chat_id, error))
        }
        Err(error) => return Err(error.into()),
    };
    let owner = sessions
        .owner_guard(&chat_id)
        .filter(|owner| owner.is_owner(&session_arc))
        .ok_or(SessionOpenError::Busy)?;
    if session.closed
        || owner_scope != send_owner_scope(&session)
        || incarnation != send_incarnation(&session)
    {
        return Err(SessionOpenError::Busy.into());
    }
    if let (Some(reload), Some(_transition)) = (staged_reload, transition) {
        reload.reconcile(&mut session);
    }
    if let Some(reason) = sealed {
        let payload = json!({"code":"chat_sealed", "error":reason.message()});
        return Ok(reject_send(
            &mut session,
            &request_id,
            StatusCode::FORBIDDEN,
            payload,
        ));
    }
    if let Some(error) =
        crate::chat::companion::command_rejection(&session.thread, &request.command)
    {
        let payload = json!({"code":"read_only_chat", "error":error});
        return Ok(reject_send(
            &mut session,
            &request_id,
            StatusCode::FORBIDDEN,
            payload,
        ));
    }
    if let Err(error) = super::queue::validate_guarded_command(&session, &request) {
        let payload = json!({"code":"authority_changed", "error":error});
        let response = reject_send(&mut session, &request_id, StatusCode::CONFLICT, payload);
        let snapshot = session.snapshot();
        session.emit(snapshot);
        return Ok(response);
    }
    let native_mutation =
        super::session::NativeMutationGuard::enter_locked(&session_arc, &mut session)
            .map_err(|error| ScratchError::new(StatusCode::CONFLICT, error))?;
    match repeated_send(&session, &request_id, &digest) {
        Some(RepeatedSend::Duplicate(receipt)) => {
            return Ok(duplicate_send(&mut session, &request_id, receipt))
        }
        Some(RepeatedSend::Conflict) => return Ok(send_id_conflict(&request_id)),
        None => {}
    }
    if app.runtime.shutdown_flag.load(Ordering::Acquire) {
        return Ok(send_error_response(
            &request_id,
            StatusCode::SERVICE_UNAVAILABLE,
            "engine_stopping",
            "Engine is stopping".into(),
        ));
    }
    if !instant_settings::admission_scope_open(&session) {
        return Err(SessionOpenError::Busy.into());
    }
    let draft = session.settings.get_mut().unwrap().draft_admission.clone();
    let needs_admission_scope = !ScopeBinding::of(&session).is_bound();
    let live_roots = (needs_admission_scope || draft_scope.is_some())
        .then(|| app.gcx.documents_state.workspace_folders.lock().unwrap());
    if send.draft_settings_token.is_some() {
        if !draft
            .as_ref()
            .zip(live_roots.as_ref())
            .zip(draft_scope.as_ref())
            .is_some_and(|((draft, roots), (folders, effective, publication))| {
                *effective == draft.receipt.effective_project_root
                    && publication.scope_is_current(&app.gcx, effective.as_deref(), folders, roots)
                    && draft.request_id == request_id
                    && draft.digest == digest
                    && super::draft_settings::ordinary_thread(&session.thread)
                    && super::draft_settings::confirmed_fields_equal(
                        &session.thread,
                        &draft.receipt.thread,
                    )
            })
        {
            return Ok(draft_error(DraftError::Stale));
        }
    } else if draft.is_some() {
        return Ok(draft_error(DraftError::Stale));
    }
    if session.command_queue_at_capacity() {
        let payload = json!({"status":"queue_full", "code":"queue_full", "error":"queue full"});
        return Ok(reject_send(
            &mut session,
            &request_id,
            StatusCode::TOO_MANY_REQUESTS,
            payload,
        ));
    }
    let admission_scope = if needs_admission_scope {
        let (_, scope) = prospective_scope
            .filter(|(folders, _)| {
                live_roots
                    .as_ref()
                    .is_some_and(|live| live.as_slice() == folders.as_slice())
            })
            .ok_or(SessionOpenError::Busy)?;
        Some(scope)
    } else {
        None
    };
    let modes = session.select_send_modes_for_admission(&app.gcx, admission_scope.as_ref());
    if modes.as_ref().is_some_and(|modes| {
        let mode = crate::yaml_configs::customization_registry::map_legacy_mode_to_id(
            &session.thread.mode,
        );
        !modes.registry.modes.contains_key(mode)
    }) {
        let (status, code, detail) = DraftError::Mode.wire();
        return Ok(reject_send(
            &mut session,
            &request_id,
            status,
            json!({"code":code,"error":detail}),
        ));
    }
    if let Some(error) = attachment_error {
        let payload = json!({"status":"invalid_content", "code":"invalid_content", "error":error});
        return Ok(reject_send(
            &mut session,
            &request_id,
            StatusCode::BAD_REQUEST,
            payload,
        ));
    }
    if let Err(error) = super::app_context::admit(&chat_id, &request) {
        let payload = json!({"status":"invalid_content", "code":"invalid_content", "error":error});
        return Ok(reject_send(
            &mut session,
            &request_id,
            StatusCode::BAD_REQUEST,
            payload,
        ));
    }
    if let Err(error) = super::queue::apply_guarded_command_authority(&session, &request) {
        super::app_context::release(&chat_id, &request_id);
        let payload = json!({"code":"authority_changed", "error":error});
        return Ok(reject_send(
            &mut session,
            &request_id,
            StatusCode::CONFLICT,
            payload,
        ));
    }
    let publish_admission_scope = admission_scope.is_some();
    if let Some(scope) = admission_scope {
        session.admission_scope = Some(scope);
    }
    let mut pin = instant_settings::SendPin::admit(&session, &request_id);
    let settings = session.settings.get_mut().unwrap();
    settings.fresh_modes = None;
    settings.last_admitted_modes.clone_from(&modes);
    pin.settings.committed_modes = modes;
    if let Some(draft) = settings.draft_admission.take() {
        pin.settings.draft_receipt = Some(draft.receipt);
    }
    let revision = pin.revision;
    pin.timing = super::request_timing::RequestTiming::enabled(accepted_at);
    if let Some(timing) = &pin.timing {
        timing.mark(super::request_timing::Stage::Queued);
    }
    session.enqueue_admitted_send(instant_settings::AdmittedSend::new(request, pin, digest));
    if publish_admission_scope {
        session.publish_scope_binding();
        sessions.refresh_scope(&chat_id, &session_arc, session.scope_binding.clone());
    }
    drop(live_roots);
    let payload = json!({"status":"queued", "client_request_id":request_id});
    session.remember_accepted_request(&request_id);
    session.emit(ChatEvent::Ack {
        client_request_id: request_id.clone(),
        accepted: true,
        result: Some(payload.clone()),
    });
    session.publish_send_event(refact_chat_api::SendEvent::SubmissionAccepted {
        request_id: request_id.clone(),
        client_message_id: send.client_message_id.clone(),
        settings_revision: revision,
        priority: send.priority,
    });
    let queue_notify = session.queue_notify.clone();
    let processor_running = session.queue_processor_running.clone();
    drop(owner);
    drop(native_mutation);
    drop(session);
    drop(worker_fence);
    if !processor_running.swap(true, Ordering::SeqCst) {
        tokio::spawn(process_command_queue(
            app.clone(),
            session_arc,
            processor_running,
        ));
    } else {
        queue_notify.notify_one();
    }
    spawn_pending_background_agent_flush(app.clone(), chat_id.clone());

    Ok(json_command_response(StatusCode::ACCEPTED, payload))
}

#[cfg(test)]
tokio::task_local! {
    static AFTER_VERSIONED_SETTINGS_STAGE: fn(&crate::global_context::GlobalContext);
}

async fn handle_versioned_settings_command(
    app: AppState,
    chat_id: String,
    command: refact_chat_api::SetParamsVersionedRequest,
) -> Result<Response<Body>, ScratchError> {
    use super::versioned_settings::MutationStatus;
    use instant_settings::StageError;
    use serde_json::json;

    const STAGE_ATTEMPTS: usize = 3;

    let refact_chat_api::SetParamsVersionedRequest {
        client_request_id,
        mutation,
    } = command;
    if let Err(error) = validate_request_id(&client_request_id) {
        return Ok(command_error_response(
            StatusCode::BAD_REQUEST,
            "invalid_command",
            error,
        ));
    }
    let mutation = match instant_settings::normalize_mutation(&mutation) {
        Ok(mutation) => mutation,
        Err(error) => return Ok(invalid_patch_response(error)),
    };
    let sessions = &app.chat.sessions;
    let session_arc =
        match get_or_create_session_with_trajectory(app.clone(), sessions, &chat_id).await {
            Ok(session) => session,
            Err(error) if error.is_worker_custody_error() => {
                return Ok(worker_custody_response(&chat_id, error))
            }
            Err(error) => return Err(error.into()),
        };
    let owner_scope = {
        let mut session = session_arc.lock().await;
        if let Err(error) = super::session_runtime::lock_live_worker_open(&app, &mut session).await
        {
            return Ok(worker_custody_response(&chat_id, error));
        }
        send_owner_scope(&session)
    };
    let request = CommandRequest {
        author: None,
        client_request_id: client_request_id.clone(),
        priority: false,
        native_approval_guard: None,
        supervision_guard: None,
        command: ChatCommand::SetParams {
            patch: mutation.patch().as_json(),
        },
    };
    let mut attempt = 0;
    loop {
        attempt += 1;
        let require_pin =
            mutation.patch().model().is_some() || mutation.patch().selects_codex_mode();
        let staged = instant_settings::stage_settings(
            &app,
            &session_arc,
            Some(mutation.patch()),
            require_pin,
        )
        .await;
        #[cfg(test)]
        let _ = AFTER_VERSIONED_SETTINGS_STAGE.try_with(|hook| hook(&app.gcx));
        let model_scope = require_pin.then(|| {
            let folders = app
                .gcx
                .documents_state
                .workspace_folders
                .lock()
                .unwrap()
                .clone();
            let publication = crate::client_state::refresh::ScopePublications::capture(&app.gcx);
            let effective =
                crate::client_state::refresh::effective_fresh_chat_root(&app.gcx, &folders);
            (folders, effective, publication)
        });
        #[cfg(test)]
        crate::client_state::refresh::before_scope_commit("set-params").await;
        let mut session = session_arc.clone().lock_owned().await;
        let busy = super::session_runtime::SessionOpenError::Busy;
        let live = sessions
            .try_read()
            .map_err(|_| super::session_runtime::SessionOpenError::Busy)?;
        if session.closed
            || !live
                .get(&chat_id)
                .is_some_and(|owner| Arc::ptr_eq(owner, &session_arc))
            || owner_scope != send_owner_scope(&session)
        {
            return Err(busy.into());
        }
        drop(live);
        let _worker_fence =
            match super::session_runtime::lock_live_worker_open(&app, &mut session).await {
                Ok(fence) => fence,
                Err(error) => return Ok(worker_custody_response(&chat_id, error)),
            };
        let native_mutation =
            super::session::NativeMutationGuard::enter_locked(&session_arc, &mut session)
                .map_err(|error| ScratchError::new(StatusCode::CONFLICT, error))?;
        let reject = |session: &mut ChatSession,
                      status: StatusCode,
                      payload: serde_json::Value,
                      reason: &str| {
            instant_settings::reject_settings_locked(
                session,
                Some(mutation.id()),
                Some(&client_request_id),
                reason,
                "mutation",
            );
            session.emit(ChatEvent::Ack {
                client_request_id: client_request_id.clone(),
                accepted: false,
                result: Some(payload.clone()),
            });
            json_command_response(status, payload)
        };
        if crate::chat::companion::is_companion(&session.thread)
            || crate::chat::companion::is_buddy_background_run(&session.thread)
            || !instant_settings::admission_scope_open(&session)
        {
            let payload = json!({"code":"settings_scope_not_allowed", "error":"Settings cannot be changed in this chat scope"});
            return Ok(reject(
                &mut session,
                StatusCode::FORBIDDEN,
                payload,
                "settings_scope_not_allowed",
            ));
        }
        if app.runtime.shutdown_flag.load(Ordering::Acquire) {
            return Ok(engine_stopping_response());
        }
        if let Err(error) = super::queue::validate_guarded_command(&session, &request) {
            let payload = json!({"code":"authority_changed", "error":error});
            return Ok(reject(
                &mut session,
                StatusCode::CONFLICT,
                payload,
                "authority_changed",
            ));
        }
        let staged = match staged {
            Ok(staged) if staged.base == session.settings_revision() => staged,
            Ok(_) if attempt < STAGE_ATTEMPTS => continue,
            Ok(_) => {
                let reason = "model_configuration_changed";
                let payload = instant_settings::conflict_payload(
                    reason,
                    session.settings_revision(),
                    "mutation",
                );
                return Ok(reject(&mut session, StatusCode::CONFLICT, payload, reason));
            }
            Err(StageError::Conflict(reason)) => {
                let payload = instant_settings::conflict_payload(
                    reason,
                    session.settings_revision(),
                    "mutation",
                );
                return Ok(reject(&mut session, StatusCode::CONFLICT, payload, reason));
            }
        };
        if let Err(error) = session
            .settings
            .get_mut()
            .unwrap()
            .cas
            .would_apply(&mutation)
        {
            let reason = instant_settings::conflict_reason(error);
            let payload =
                instant_settings::conflict_payload(reason, session.settings_revision(), "mutation");
            return Ok(reject(&mut session, StatusCode::CONFLICT, payload, reason));
        }
        let provider_thread = session.thread.clone();
        let mut prepared =
            instant_settings::PreparedSettingsCommit::new(&session, &mutation, &staged);
        let model_roots = model_scope
            .as_ref()
            .map(|_| app.gcx.documents_state.workspace_folders.lock().unwrap());
        if model_scope.as_ref().zip(model_roots.as_ref()).is_some_and(
            |((folders, effective, publication), roots)| {
                !staged.caps_are_current(&app.gcx, effective.as_deref())
                    || !publication.scope_is_current(&app.gcx, effective.as_deref(), folders, roots)
            },
        ) {
            drop(model_roots);
            let reason = "model_configuration_changed";
            let payload =
                instant_settings::conflict_payload(reason, session.settings_revision(), "mutation");
            return Ok(reject(&mut session, StatusCode::CONFLICT, payload, reason));
        }
        if let Err(error) = super::queue::apply_guarded_command_authority(&session, &request) {
            let payload = json!({"code":"authority_changed", "error":error});
            return Ok(reject(
                &mut session,
                StatusCode::CONFLICT,
                payload,
                "authority_changed",
            ));
        }
        let outcome = prepared.commit(&mut session, &mutation);
        drop(model_roots);
        let (status, payload, changed) = match outcome {
            Ok(outcome) => {
                prepared.finish(&mut session, &mutation, &staged, &outcome);
                let changed = matches!(
                    outcome.status,
                    MutationStatus::Applied {
                        changed: true
                    }
                );
                let result = instant_settings::mutation_payload(outcome);
                (
                    StatusCode::OK,
                    json!({"status":result["status"], "settings":result}),
                    changed,
                )
            }
            Err(error) => {
                let reason = instant_settings::conflict_reason(error);
                let payload = instant_settings::conflict_payload(
                    reason,
                    session.settings_revision(),
                    "mutation",
                );
                return Ok(reject(&mut session, StatusCode::CONFLICT, payload, reason));
            }
        };
        session.remember_accepted_request(&client_request_id);
        session.emit(ChatEvent::Ack {
            client_request_id,
            accepted: true,
            result: Some(payload.clone()),
        });
        let refresh_code_mode =
            !crate::tools::tools_list::same_provider_thread(&session.thread, &provider_thread);
        if refresh_code_mode {
            let background_app = app.clone();
            let target = Arc::downgrade(&session_arc);
            super::observations::publish(
                &app,
                &session_arc,
                &mut session,
                super::observations::Kind::CodeMode,
                async move {
                    if let Some(target) = target.upgrade() {
                        super::generation::refresh_code_mode_status(&background_app, &target).await;
                    }
                },
            );
        }
        drop(native_mutation);
        drop(session);
        if changed {
            super::trajectories::maybe_save_trajectory_background(app, session_arc);
        }
        return Ok(json_command_response(status, payload));
    }
}

fn custody_notice(
    chat_id: &str,
    error: &super::session_runtime::SessionOpenError,
) -> serde_json::Value {
    use super::session_runtime::SessionOpenError::*;
    let (state, detail, actions) = match error {
        WorkerHistoryReadOnly => ("transferred", "This worker no longer controls its task, board, or checkout. Its history can still be opened. Detach to continue discussing it in a new ordinary chat, or ask the active planner to assign a new worker.",
            serde_json::json!(["detach", "request_reassignment", "inspect_history", "yield"])),
        WorkerReplaced => ("transfer_in_progress", "Task execution is fenced while another attempt claims custody. Inspect history if available, ask the active planner for reassignment, or yield and retry the custody check later.",
            serde_json::json!(["request_reassignment", "inspect_history", "yield"])),
        _ => ("backing_unverified", "The engine could not verify this worker's backing or identity. No execution or history import from unverified backing is allowed. Ask the active planner to verify the task record or assign a new worker, or yield.",
            serde_json::json!(["request_reassignment", "yield"])),
    };
    serde_json::json!({
        "code": "worker_custody_transfer",
        "error": detail,
        "chat_id": chat_id,
        "custody_state": state,
        "execution_allowed": false,
        "recovery_command": "recover_worker_custody",
        "recovery_actions": actions,
    })
}

fn worker_custody_response(
    chat_id: &str,
    error: super::session_runtime::SessionOpenError,
) -> Response<Body> {
    json_command_response(error.status_code(), custody_notice(chat_id, &error))
}

async fn handle_worker_custody_recovery(
    app: AppState,
    chat_id: String,
    body: Bytes,
) -> Result<Response<Body>, ScratchError> {
    use super::session_runtime::SessionOpenError;
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RecoveryRequest {
        #[serde(rename = "type")]
        _kind: String,
        client_request_id: String,
        action: RecoveryAction,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum RecoveryAction {
        Detach,
        RequestReassignment,
        InspectHistory,
        Yield,
    }
    let request: RecoveryRequest = serde_json::from_slice(&body).map_err(|error| {
        ScratchError::new(
            StatusCode::BAD_REQUEST,
            format!("Invalid worker custody recovery request: {error}"),
        )
    })?;
    validate_request_id(&request.client_request_id)
        .map_err(|error| ScratchError::new(StatusCode::BAD_REQUEST, error))?;
    if app.chat.sessions.committed_session(&chat_id).is_none()
        && crate::tasks::storage::worker_chat_reserved(app.gcx.clone(), &chat_id).await == Ok(false)
    {
        return Ok(command_error_response(
            StatusCode::CONFLICT,
            "worker_custody_not_applicable",
            "No task worker custody record was found.".into(),
        ));
    }
    let opened = super::session_runtime::open_chat_session(app.clone(), &chat_id, None).await;
    let (error, history) = match opened {
        Ok(opened) => {
            let mut session = opened.session.lock().await;
            if !app
                .chat
                .sessions
                .is_committed_owner(&chat_id, &opened.session)
            {
                return Err(SessionOpenError::Busy.into());
            }
            match super::session_runtime::lock_live_worker_open(&app, &mut session).await {
                Ok(_) => {
                    return Ok(command_error_response(
                        StatusCode::CONFLICT,
                        "worker_custody_not_applicable",
                        "This conversation has no retired or fenced worker custody to recover."
                            .into(),
                    ))
                }
                Err(error) if error.is_worker_custody_error() => {
                    let history = (matches!(request.action, RecoveryAction::Detach)
                        && error == SessionOpenError::WorkerHistoryReadOnly)
                        .then(|| {
                            session.work_project_root.clone().map(|root| {
                                (
                                    root,
                                    super::trajectories::detached_worker_history(&session.messages),
                                )
                            })
                        })
                        .flatten();
                    (error, history)
                }
                Err(error) => return Err(error.into()),
            }
        }
        Err(error) if error.is_worker_custody_error() => (error, None),
        Err(error) => return Err(error.into()),
    };
    let mut notice = custody_notice(&chat_id, &error);
    notice["client_request_id"] = request.client_request_id.into();
    match request.action {
        RecoveryAction::Detach => {
            let Some((root, history)) = history else {
                notice["next_step"] = "Detach requires a verified source project. Inspect history or ask the active planner for reassignment instead.".into();
                return Ok(json_command_response(error.status_code(), notice));
            };
            let (id, revision) = match super::session_runtime::create_worker_recovery_chat(
                &app, root, history,
            )
            .await
            {
                Ok(result) => result,
                Err(error) => return Ok(fresh_chat_error_response(error)),
            };
            notice["status"] = "detached".into();
            notice["detached_chat_id"] = id.into();
            notice["settings_revision"] = serde_json::json!(revision);
        }
        RecoveryAction::RequestReassignment => {
            notice["status"] = "planner_required".into();
            notice["next_step"] = "Ask the active task planner to inspect the current card and decide whether to keep its successor or start a new worker. No reassignment was made.".into();
        }
        RecoveryAction::InspectHistory if error != SessionOpenError::WorkerIdentityInvalid => {
            notice["status"] = "inspect_history".into();
            notice["next_step"] =
                "Open or subscribe to the original chat to inspect its history.".into();
        }
        RecoveryAction::InspectHistory => {
            return Ok(json_command_response(error.status_code(), notice))
        }
        RecoveryAction::Yield => notice["status"] = "yielded".into(),
    }
    Ok(json_command_response(StatusCode::OK, notice))
}

async fn handle_open_chat(
    app: AppState,
    chat_id: String,
    command: refact_chat_api::OpenChatRequest,
) -> Result<Response<Body>, ScratchError> {
    use super::session_runtime::{SessionOpenError, open_chat_session};
    use super::versioned_settings::OrdinaryPatch;
    use serde_json::json;

    if let Err(error) = validate_request_id(&command.client_request_id) {
        return Ok(command_error_response(
            StatusCode::BAD_REQUEST,
            "invalid_command",
            error,
        ));
    }
    let seed = match command
        .seed
        .as_ref()
        .map(OrdinaryPatch::normalize)
        .transpose()
    {
        Ok(seed) => seed,
        Err(error) => return Ok(invalid_patch_response(error)),
    };
    if app.runtime.shutdown_flag.load(Ordering::Acquire) {
        return Ok(engine_stopping_response());
    }
    let result = if let Some(worker) = command.resume_worker {
        if seed.is_some() {
            return Ok(command_error_response(
                StatusCode::BAD_REQUEST,
                "invalid_command",
                "A worker resume cannot seed a chat.".into(),
            ));
        }
        if worker != app.gcx.event_bus_instance_id {
            return Ok(command_error_response(
                StatusCode::CONFLICT,
                "worker_changed",
                "The worker changed before the chat was reopened.".into(),
            ));
        }
        super::session_runtime::resume_existing_chat(app.clone(), &chat_id).await
    } else {
        open_chat_session(app.clone(), &chat_id, seed).await
    };
    let opened = match result {
        Ok(opened) => opened,
        Err(SessionOpenError::NotFound) => {
            return Ok(command_error_response(
                StatusCode::NOT_FOUND,
                "chat_not_found",
                "Chat not found.".into(),
            ));
        }
        Err(SessionOpenError::SeedConflict {
            reason,
            revision,
        }) => {
            return Ok(json_command_response(
                StatusCode::CONFLICT,
                instant_settings::conflict_payload(reason, revision, "open"),
            ));
        }
        Err(error) if error.is_worker_custody_error() => {
            return Ok(worker_custody_response(&chat_id, error))
        }
        Err(error) => return Err(error.into()),
    };
    let mut session = opened.session.lock().await;
    let custody = match super::session_runtime::lock_live_worker_open(&app, &mut session).await {
        Ok(_) => None,
        Err(error) if error.is_worker_custody_error() => Some(custody_notice(&chat_id, &error)),
        Err(error) => return Err(error.into()),
    };
    if custody.is_none() {
        crate::ext::hooks_runner::warm_prompt_hook_at_open(
            &app.gcx,
            session.work_project_root.clone(),
        );
    }
    if opened.created && session.thread.include_project_info {
        let gcx = app.gcx.clone();
        let binding = crate::yaml_configs::mode_scope::ScopeBinding::of(&session);
        tokio::spawn(async move {
            let scope = binding.resolve(&gcx);
            let _ = gcx.preamble_cache.discovery(&gcx, &scope).await;
        });
    }
    let revision = session.settings_revision();
    let mut payload = json!({
        "status": if opened.created { "created" } else { "existing" },
        "client_request_id": command.client_request_id,
        "settings_revision": revision,
        "incarnation": revision.incarnation().to_string(),
    });
    if let Some(custody) = custody {
        payload["worker_custody"] = custody;
    }
    Ok(json_command_response(StatusCode::OK, payload))
}

pub(super) async fn apply_open_seed(
    app: &AppState,
    candidate: &Arc<tokio::sync::Mutex<ChatSession>>,
    seed: super::versioned_settings::OrdinaryPatch,
) -> Result<(), super::session_runtime::SessionOpenError> {
    use refact_chat_api::versioned_settings::SettingsMutationId;
    use super::session_runtime::SessionOpenError;
    use super::versioned_settings::SettingsMutation;

    let staged = instant_settings::stage_settings(app, candidate, Some(&seed), false).await;
    let mut session = candidate.lock().await;
    let revision = session.settings_revision();
    let staged = staged.map_err(|instant_settings::StageError::Conflict(reason)| {
        SessionOpenError::SeedConflict {
            reason,
            revision,
        }
    })?;
    debug_assert_eq!(staged.base, revision);
    let mutation = SettingsMutation::new(
        SettingsMutationId::try_from(uuid::Uuid::new_v4()).expect("v4 UUID is never nil"),
        revision,
        seed,
    );
    instant_settings::apply_versioned_locked(&mut session, &mutation, &staged).map_err(
        |error| SessionOpenError::SeedConflict {
            reason: instant_settings::conflict_reason(error),
            revision: session.settings_revision(),
        },
    )?;
    Ok(())
}

pub async fn handle_v1_chat_cancel_queued(
    State(app): State<AppState>,
    Path((chat_id, client_request_id)): Path<(String, String)>,
    Query(query): Query<prompt_stop::CancelQuery>,
) -> Result<Response<Body>, ScratchError> {
    validate_trajectory_id(&chat_id)?;

    let sessions = app.chat.sessions.clone();

    let session_arc =
        get_or_create_session_with_trajectory(app.clone(), &sessions, &chat_id).await?;
    let mut session = session_arc.lock().await;
    if let Err(error) = super::session_runtime::lock_live_worker_open(&app, &mut session).await {
        return if error.is_worker_custody_error() {
            Ok(worker_custody_response(&chat_id, error))
        } else {
            Err(error.into())
        };
    }

    let native_mutation =
        super::session::NativeMutationGuard::enter_locked(&session_arc, &mut session)
            .map_err(|error| ScratchError::new(StatusCode::CONFLICT, error))?;
    if query.stops_the_prompt() {
        let stop = prompt_stop::PromptStop::apply(&app, &mut session, &client_request_id);
        drop(session);
        drop(native_mutation);
        return Ok(stop.finish(&app, session_arc).await);
    }
    if cancel_queued_locked(&mut session, &chat_id, &client_request_id) {
        Ok(Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "application/json")
            .body(Body::from(r#"{"status":"cancelled"}"#))
            .unwrap())
    } else {
        Ok(Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header("Content-Type", "application/json")
            .body(Body::from(r#"{"status":"not_found"}"#))
            .unwrap())
    }
}

pub async fn handle_v1_chat_reprioritize_queued(
    State(app): State<AppState>,
    Path((chat_id, client_request_id)): Path<(String, String)>,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    validate_trajectory_id(&chat_id)?;
    let patch: QueuePriorityPatch = serde_json::from_slice(&body_bytes)
        .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, format!("Invalid JSON: {}", e)))?;

    let Some(session_arc) = app.chat.sessions.read().await.get(&chat_id).cloned() else {
        return Ok(Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header("Content-Type", "application/json")
            .body(Body::from(r#"{"status":"not_found"}"#))
            .unwrap());
    };
    let mut session = session_arc.lock().await;
    if let Err(error) = super::session_runtime::lock_live_worker_open(&app, &mut session).await {
        return if error.is_worker_custody_error() {
            Ok(worker_custody_response(&chat_id, error))
        } else {
            Err(error.into())
        };
    }

    let _native_mutation =
        super::session::NativeMutationGuard::enter_locked(&session_arc, &mut session)
            .map_err(|error| ScratchError::new(StatusCode::CONFLICT, error))?;
    if session.reprioritize_queued_command(&client_request_id, patch.priority) {
        Ok(Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "application/json")
            .body(Body::from(r#"{"status":"updated"}"#))
            .unwrap())
    } else {
        Ok(Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header("Content-Type", "application/json")
            .body(Body::from(r#"{"status":"not_found"}"#))
            .unwrap())
    }
}

#[cfg(test)]
pub(super) async fn test_app_with_workspace(root: &std::path::Path) -> AppState {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let app = AppState::from_gcx(gcx).await;
    *app.workspace
        .documents_state
        .workspace_folders
        .lock()
        .unwrap() = vec![root.to_path_buf()];
    app
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call_validation::{ChatContent, ChatToolCall, ChatToolFunction};
    use crate::chat::types::SessionState;
    use serde_json::json;
    use std::sync::atomic::Ordering;

    type SizingKey = (String, u64);
    static SIZING_GATES: std::sync::LazyLock<
        std::sync::Mutex<HashMap<SizingKey, SnapshotSizingGate>>,
    > = std::sync::LazyLock::new(Default::default);

    pub(super) struct SnapshotSizingGate {
        entered: tokio::sync::oneshot::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    }

    impl SnapshotSizingGate {
        pub(super) fn park(self) {
            if self.entered.send(()).is_ok() {
                match self
                    .release
                    .recv_timeout(std::time::Duration::from_secs(15))
                {
                    Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {}
                    Err(error) => panic!("snapshot sizing never released: {error}"),
                }
            }
        }
    }

    pub(super) fn take_snapshot_sizing_gate(chat_id: &str, seq: u64) -> Option<SnapshotSizingGate> {
        SIZING_GATES.lock().unwrap().remove(&(chat_id.into(), seq))
    }

    fn park_snapshot_sizing(
        chat_id: &str,
        seq: u64,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (entered, observed) = tokio::sync::oneshot::channel();
        let (release, parked) = std::sync::mpsc::channel();
        assert!(SIZING_GATES
            .lock()
            .unwrap()
            .insert(
                (chat_id.into(), seq),
                SnapshotSizingGate {
                    entered,
                    release: parked
                },
            )
            .is_none());
        (observed, release)
    }

    #[test]
    fn chunked_snapshot_bootstrap_preserves_message_order_and_bounds_events() {
        let messages = (0..70)
            .map(|index| {
                ChatMessage::new(
                    "user".to_string(),
                    format!("{index}:{}", "x".repeat(48 * 1024)),
                )
            })
            .collect::<Vec<_>>();
        let expected = messages
            .iter()
            .map(|message| message.content.content_text_only())
            .collect::<Vec<_>>();
        let mut plan = SnapshotChunkPlan::default();
        let cancelled = AtomicBool::new(false);
        while plan.index < messages.len() {
            plan.measure_batch(&messages, &cancelled);
        }
        let mut rest = messages.as_slice();
        let chunks = plan
            .finish()
            .into_iter()
            .map(|len| {
                let (chunk, tail) = rest.split_at(len);
                rest = tail;
                chunk
            })
            .collect::<Vec<_>>();
        let actual = chunks
            .iter()
            .flat_map(|chunk| chunk.iter())
            .map(|message| message.content.content_text_only())
            .collect::<Vec<_>>();

        assert_eq!(actual, expected);
        assert!(chunks.len() > 1);
        assert!(chunks
            .iter()
            .all(|chunk| chunk.len() <= SNAPSHOT_CHUNK_MAX_MESSAGES));
        assert!(chunks.iter().all(|chunk| {
            chunk.len() == 1
                || serde_json::to_vec(chunk).unwrap().len()
                    <= SNAPSHOT_CHUNK_TARGET_BYTES + SNAPSHOT_CHUNK_MAX_MESSAGES * 2
        }));
    }

    #[tokio::test]
    async fn question_answers_need_a_bounded_request_id() {
        let root = tempfile::tempdir().unwrap();
        let app = test_app_with_workspace(root.path()).await;
        let chat_id = uuid::Uuid::new_v4().to_string();
        let live = ChatSession::new(chat_id.clone());
        live.queue_processor_running.store(true, Ordering::SeqCst);
        let session = Arc::new(Mutex::new(live));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.clone(), session.clone());
        let base = "a".repeat(refact_chat_api::MAX_CLIENT_MESSAGE_ID_CHARS - 1);
        let answer = |id: &str| {
            json!({"type": "answer_questions", "client_request_id": id,
                   "tool_call_id": "ask", "answers": []})
        };
        let response = |id: &str| {
            json!({"type": "submit_question_response", "client_request_id": id,
                   "tool_call_id": "ask", "asked_at_ms": 5,
                   "response": {"answers": [], "overall_comments": ""}})
        };
        for (body, status) in [
            (answer(&format!("{base}aa")), StatusCode::BAD_REQUEST),
            (response(&format!("{base}aa")), StatusCode::BAD_REQUEST),
            (answer("answer\nid"), StatusCode::BAD_REQUEST),
            (response("answer\nid"), StatusCode::BAD_REQUEST),
            (answer(&format!("{base}1")), StatusCode::ACCEPTED),
            (response(&format!("{base}2")), StatusCode::ACCEPTED),
        ] {
            let reply = handle_v1_chat_command(
                State(app.clone()),
                Path(chat_id.clone()),
                serde_json::to_vec(&body).unwrap().into(),
            )
            .await
            .unwrap();
            assert_eq!(reply.status(), status, "{}", body["client_request_id"]);
        }
        let queued: Vec<_> = session
            .lock()
            .await
            .command_queue
            .iter()
            .map(|request| request.client_request_id.clone())
            .collect();
        assert_eq!(queued, [format!("{base}1"), format!("{base}2")]);
    }

    #[tokio::test]
    async fn guarded_retry_conflicts_before_enqueue_and_withholds_queued_ack() {
        let root = tempfile::tempdir().unwrap();
        let app = test_app_with_workspace(root.path()).await;
        let chat_id = uuid::Uuid::new_v4().to_string();
        let mut live = ChatSession::new(chat_id.clone());
        live.add_message(ChatMessage {
            message_id: "original".into(),
            ..ChatMessage::new("user".into(), "original text".into())
        });
        live.add_message(ChatMessage::new("assistant".into(), "later".into()));
        live.queue_processor_running.store(true, Ordering::SeqCst);
        let mut events = live.subscribe();
        let revision = String::from(live.settings_revision());
        let session = Arc::new(Mutex::new(live));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.clone(), session.clone());
        let valid = json!({
            "type":"retry_from_index", "client_request_id":"guarded", "index":0,
            "content":"edited", "expected_message_id":"original", "expected_settings_revision":revision,
        });
        for (state, field, value, code) in [
            (SessionState::Idle, "index", json!(1), "stale_retry"),
            (
                SessionState::Idle,
                "expected_settings_revision",
                json!("stale"),
                "stale_retry",
            ),
            (
                SessionState::Idle,
                "expected_message_id",
                json!(null),
                "stale_retry",
            ),
            (SessionState::Generating, "index", json!(0), "busy"),
            (SessionState::ExecutingTools, "index", json!(0), "busy"),
            (SessionState::Paused, "index", json!(0), "busy"),
        ] {
            session.lock().await.set_runtime_state(state, None);
            let mut body = valid.clone();
            body[field] = value;
            let response = handle_v1_chat_command(
                State(app.clone()),
                Path(chat_id.clone()),
                serde_json::to_vec(&body).unwrap().into(),
            )
            .await
            .unwrap();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let body: serde_json::Value =
                serde_json::from_slice(&hyper::body::to_bytes(response.into_body()).await.unwrap())
                    .unwrap();
            assert_eq!(body["code"], code);
            assert!(session.lock().await.command_queue.is_empty());
        }

        session
            .lock()
            .await
            .set_runtime_state(SessionState::Error, Some("recoverable".into()));
        let response = handle_v1_chat_command(
            State(app),
            Path(chat_id),
            serde_json::to_vec(&valid).unwrap().into(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let live = session.lock().await;
        assert_eq!(live.command_queue.len(), 1);
        assert_eq!(live.messages.len(), 2);
        while let Ok(raw) = events.try_recv() {
            let event = serde_json::from_str::<EventEnvelope>(&raw).unwrap().event;
            assert!(!matches!(
                event,
                ChatEvent::Ack {
                    accepted: true,
                    ..
                }
            ));
        }
    }

    #[tokio::test]
    async fn existing_send_reaches_provider_while_registry_writers_are_held() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (app, session) =
            super::super::generation_retry_tests::generation_fixture(address).await;
        let (chat_id, model_id) = {
            let session = session.lock().await;
            (session.chat_id.clone(), session.thread.model.clone())
        };
        let (provider_id, model_name) = model_id.split_once('/').unwrap();
        let mut provider = crate::providers::custom::CustomProvider::default();
        provider.custom_models.insert(
            model_name.to_owned(),
            refact_core::provider_types::CustomModelConfig {
                pricing: Some(refact_core::provider_types::ModelPricing {
                    prompt: 2.0,
                    generated: 4.0,
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        app.model.providers.write().await.add(Box::new(
            crate::providers::instance::ProviderInstance::from_inner(
                provider_id,
                Box::new(provider),
            ),
        ));
        let mut caps = (*app.gcx.published_chat_caps.load_full().unwrap().caps).clone();
        Arc::make_mut(caps.chat_models.get_mut(&model_id).unwrap()).pricing =
            Some(refact_core::provider_types::ModelPricing {
                prompt: 8.0,
                generated: 16.0,
                ..Default::default()
            });
        crate::global_context::tests::install_stamped_caps(
            &app.gcx,
            Arc::new(caps),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_secs(),
        )
        .await;
        let (hits, server) = super::super::generation_retry_tests::serve_statuses(
            listener,
            vec![(200, None, concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"registry test answer\"}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":500,\"total_tokens\":1500}}\n\n",
                "data: [DONE]\n\n",
            ))],
        ).await;
        let server = tokio_util::task::AbortOnDropHandle::new(server);
        let mut events = session.lock().await.subscribe();
        let providers = app.model.providers.write().await;
        let sessions = app.chat.sessions.write().await;
        let request_id = "send-during-registry-writes";
        let mut accepted = false;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let response = handle_v1_chat_command(
                State(app.clone()), Path(chat_id),
                serde_json::to_vec(&json!({
                    "type": "user_message", "client_request_id": request_id,
                    "content": "registry test question",
                })).unwrap().into(),
            ).await.unwrap();
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            accepted = true;
            loop {
                let raw = events.recv().await.unwrap();
                let event = serde_json::from_str::<EventEnvelope>(&raw).unwrap().event;
                match event {
                    ChatEvent::MessageAdded { message, .. }
                        if message.role == "assistant"
                            && message.content.content_text_only() == "registry test answer" => {
                        let usage = message.usage.expect("provider usage must be recorded");
                        assert_eq!(usage.total_tokens, 1500);
                        let cost = usage.metering_usd.expect("committed model pricing must be used");
                        assert!((cost.total_usd - 0.004).abs() < 1e-10);
                        break;
                    }
                    ChatEvent::MessageAdded { message, .. } if message.role == "error" => {
                        panic!("Send failed: {}", message.content.content_text_only());
                    }
                    _ => {}
                }
            }
            assert_eq!(hits.load(Ordering::SeqCst), 1);
        }).await.unwrap_or_else(|error| panic!(
            "Send did not complete with writers held: {error}; accepted={accepted}, provider hits={}",
            hits.load(Ordering::SeqCst),
        ));
        drop(sessions);
        drop(providers);
        session.lock().await.close_event_channel();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn accepted_send_survives_model_cache_refresh() {
        let root = tempfile::tempdir().unwrap();
        let app = test_app_with_workspace(root.path()).await;
        let model = instant_settings::install_test_send_caps(&app).await;
        let chat_id = uuid::Uuid::new_v4().to_string();
        let mut live = ChatSession::new(chat_id.clone());
        let request_id = "send-before-cache-refresh";
        live.thread.model = model;
        live.queue_processor_running.store(true, Ordering::SeqCst);
        let running = live.queue_processor_running.clone();
        let mut events = live.subscribe();
        let session = Arc::new(Mutex::new(live));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.clone(), session.clone());
        let response = handle_v1_chat_command(
            State(app.clone()),
            Path(chat_id),
            serde_json::to_vec(&json!({
                "type":"user_message", "client_request_id":request_id,
                "content":"a queued message"
            }))
            .unwrap()
            .into(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let body: serde_json::Value =
            serde_json::from_slice(&hyper::body::to_bytes(response.into_body()).await.unwrap())
                .unwrap();
        assert_eq!(body["client_request_id"], request_id);

        let next = |raw: Arc<String>| serde_json::from_str::<EventEnvelope>(&raw).unwrap().event;
        let mut accepted = None;
        while let Ok(raw) = events.try_recv() {
            match next(raw) {
                ChatEvent::Ack {
                    client_request_id,
                    accepted: true,
                    result,
                } => {
                    assert_eq!(client_request_id, request_id);
                    assert_eq!(result, Some(body.clone()));
                    assert!(accepted.replace(client_request_id).is_none());
                }
                ChatEvent::Ack {
                    accepted: false, ..
                }
                | ChatEvent::SendEvent {
                    event:
                        refact_chat_api::SendEvent::SubmissionRejected {
                            ..
                        },
                    ..
                } => {
                    panic!("unexpected rejection before the queue was released")
                }
                _ => {}
            }
        }
        assert_eq!(accepted.as_deref(), Some(request_id));
        app.gcx.client_state_refresh.caps_changed();
        let worker = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(process_command_queue(
            app,
            session.clone(),
            running,
        )));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                match next(events.recv().await.unwrap()) {
                    ChatEvent::Ack {
                        accepted: false, ..
                    }
                    | ChatEvent::SendEvent {
                        event:
                            refact_chat_api::SendEvent::SubmissionRejected {
                                ..
                            },
                        ..
                    } => {
                        panic!("model cache refresh must not reject an accepted Send")
                    }
                    ChatEvent::MessageAdded {
                        message, ..
                    } if message.role == "user" => break,
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(
            session
                .lock()
                .await
                .messages
                .iter()
                .filter(|m| m.role == "user")
                .count(),
            1
        );
        drop(worker);
    }

    #[tokio::test]
    async fn legacy_versioned_code_mode_toggles_are_validated_no_ops() {
        let root = tempfile::tempdir().unwrap();
        let app = test_app_with_workspace(root.path()).await;
        let chat_id = "code-mode-set-params";
        let session =
            get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, chat_id)
                .await
                .unwrap();
        let (mut events, prefix, revision, version) = {
            let mut session = session.lock().await;
            assert_eq!(session.thread.code_mode_enabled, Some(true));
            session.thread.frozen_request_prefix =
                Some(super::super::trajectories::new_frozen_request_prefix(
                    Some("frozen".into()),
                    json!([]),
                ));
            (
                session.subscribe(),
                session.thread.frozen_request_prefix.clone(),
                session.settings_revision(),
                session.trajectory_version,
            )
        };
        for (i, enabled) in [json!(true), json!(false), json!(null), json!("false")]
            .into_iter()
            .enumerate()
        {
            let invalid = enabled.is_string();
            let body = serde_json::to_vec(&json!({
                "client_request_id": format!("code-mode-{i}"),
                "type": "set_params_versioned",
                "mutation": {"expected_revision":revision, "mutation_id":uuid::Uuid::new_v4(), "patch":{"code_mode_enabled":enabled}},
            })).unwrap();
            let response =
                handle_v1_chat_command(State(app.clone()), Path(chat_id.into()), body.into())
                    .await
                    .unwrap();
            assert_eq!(
                response.status(),
                if invalid {
                    StatusCode::BAD_REQUEST
                } else {
                    StatusCode::OK
                }
            );
            let live = session.lock().await;
            assert_eq!(live.thread.code_mode_enabled, Some(true));
            assert_eq!(live.thread.frozen_request_prefix, prefix);
            assert_eq!(live.settings_revision(), revision);
            assert_eq!(live.trajectory_version, version);
            let mut updated = Vec::new();
            while let Ok(event) = events.try_recv() {
                let event: serde_json::Value = serde_json::from_str(&event).unwrap();
                if event["type"] == "thread_updated" {
                    updated.extend(event.get("code_mode_enabled").cloned());
                }
            }
            assert_eq!(
                updated,
                if invalid {
                    Vec::new()
                } else {
                    vec![json!(true)]
                }
            );
        }
    }

    #[tokio::test]
    async fn multiplex_validates_all_ids_before_loading_sessions() {
        let workspace = tempfile::tempdir().unwrap();
        let app = test_app_with_workspace(workspace.path()).await;
        let params = HashMap::from([(
            "chat_ids".into(),
            r#"["would-create-session","../invalid"]"#.into(),
        )]);
        assert!(
            handle_v1_chats_subscribe_many(State(app.clone()), axum::extract::Query(params))
                .await
                .is_err()
        );
        assert!(app.chat.sessions.read().await.is_empty());
    }

    #[tokio::test]
    async fn multiplex_bootstrap_is_concurrent_ordered_and_dropped_with_body() {
        use hyper::body::HttpBody;
        let workspace = tempfile::tempdir().unwrap();
        let app = test_app_with_workspace(workspace.path()).await;
        let first = Arc::new(tokio::sync::Mutex::new(ChatSession::new(
            "mux-first".into(),
        )));
        let second = Arc::new(tokio::sync::Mutex::new(ChatSession::new(
            "mux-second".into(),
        )));
        {
            let mut sessions = app.chat.sessions.write().await;
            sessions.insert("mux-first".into(), first.clone());
            sessions.insert("mux-second".into(), second.clone());
        }
        let blocked = first.lock().await;
        let params = HashMap::from([
            (
                "chat_ids".into(),
                r#"["mux-first","mux-second","mux-second"]"#.into(),
            ),
            ("snapshot_chunks".into(), "1".into()),
            ("per_chat_close".into(), "1".into()),
        ]);
        let mut body =
            handle_v1_chats_subscribe_many(State(app.clone()), axum::extract::Query(params))
                .await
                .unwrap()
                .into_body();
        async fn next(body: &mut Body) -> serde_json::Value {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    let bytes = body.data().await.unwrap().unwrap();
                    let text = std::str::from_utf8(&bytes).unwrap();
                    if let Some(json) = text.strip_prefix("data: ") {
                        return serde_json::from_str(json.trim()).unwrap();
                    }
                }
            })
            .await
            .expect("ready chat must not wait for blocked chat")
        }
        let snapshot = next(&mut body).await;
        assert_eq!(snapshot["chat_id"], "mux-second");
        assert_eq!(snapshot["type"], "snapshot");
        assert_eq!(next(&mut body).await["type"], "snapshot_end");
        assert_eq!(second.lock().await.event_tx.receiver_count(), 1);
        drop(blocked);
        let first_snapshot = next(&mut body).await;
        assert_eq!(first_snapshot["chat_id"], "mux-first");
        assert_eq!(first_snapshot["type"], "snapshot");
        assert_eq!(next(&mut body).await["type"], "snapshot_end");
        let sender = second.lock().await.event_tx.clone();
        sender.send(Arc::new(r#"{"chat_id":"mux-second","seq":"1","type":"stream_started","message_id":"ordered"}"#.into())).unwrap();
        let event = next(&mut body).await;
        assert_eq!(event["type"], "stream_started");
        assert_eq!(event["seq"], "1");
        first.lock().await.close_event_channel();
        let closed = next(&mut body).await;
        assert_eq!(closed["chat_id"], "mux-first");
        assert_eq!(closed["type"], "subscription_closed");
        drop(body);
        assert_eq!(sender.receiver_count(), 0);
        assert_eq!(first.lock().await.event_tx.receiver_count(), 0);
    }

    async fn insert_test_session(
        app: &AppState,
        chat_id: &str,
    ) -> Arc<tokio::sync::Mutex<ChatSession>> {
        let session = Arc::new(tokio::sync::Mutex::new(ChatSession::new(chat_id.into())));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.into(), session.clone());
        session
    }

    #[tokio::test]
    async fn unchunked_bootstrap_stamps_process_identity_without_changing_the_event() {
        let workspace = tempfile::tempdir().unwrap();
        let app = test_app_with_workspace(workspace.path()).await;
        let chat_id = "worker-identity";
        let session = insert_test_session(&app, chat_id).await;
        let seq = 9_007_199_254_740_993;
        session.lock().await.event_seq = seq;
        let params = HashMap::from([("chat_id".into(), chat_id.into())]);
        let mut body = handle_v1_chat_subscribe(State(app), axum::extract::Query(params))
            .await
            .unwrap()
            .into_body();
        let frame = next_mux_frame(&mut body).await.unwrap();
        assert_eq!(frame["engine_instance_id"], native_engine_identity());
        assert_eq!(frame["seq"], seq.to_string());
        assert!(frame.get("snapshot_chunked").is_none());
        let envelope: EventEnvelope = serde_json::from_value(frame).unwrap();
        assert_eq!(envelope.chat_id, chat_id);
        assert_eq!(envelope.seq, seq);
        assert!(matches!(envelope.event, ChatEvent::Snapshot { .. }));
    }

    /// Reads the next `data:` frame; `None` means the body reached EOF. Panics on a body error.
    async fn next_mux_frame(body: &mut Body) -> Option<serde_json::Value> {
        use hyper::body::HttpBody;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let bytes = match body.data().await {
                    None => return None,
                    Some(Ok(bytes)) => bytes,
                    Some(Err(error)) => panic!("multiplexed body must not error: {error}"),
                };
                let text = std::str::from_utf8(&bytes).unwrap();
                if let Some(json) = text.strip_prefix("data: ") {
                    return Some(serde_json::from_str(json.trim()).unwrap());
                }
            }
        })
        .await
        .expect("multiplexed frame must arrive")
    }

    /// After every chat has bootstrapped, any further snapshot is an unexpected re-subscribe.
    async fn next_mux_frame_after_bootstrap(body: &mut Body) -> Option<serde_json::Value> {
        let frame = next_mux_frame(body).await?;
        assert!(
            !matches!(frame["type"].as_str(), Some("snapshot" | "snapshot_end")),
            "unexpected snapshot after bootstrap: {frame}"
        );
        Some(frame)
    }

    #[tokio::test]
    async fn code_mode_snapshot_wait_does_not_hold_preparation_permit() {
        let workspace = tempfile::tempdir().unwrap();
        let app = test_app_with_workspace(workspace.path()).await;
        let blocked = insert_test_session(&app, "snapshot-held").await;
        let free = insert_test_session(&app, "snapshot-free").await;
        let held = blocked.lock().await;
        let permits = Arc::new(Semaphore::new(1));
        let mut waiting = Box::pin(prepare_snapshot_job(
            app.clone(),
            blocked.clone(),
            "snapshot-held".into(),
            false,
            false,
            permits.clone(),
        ));
        assert!(futures::poll!(&mut waiting).is_pending());
        assert!(permits.try_acquire().is_ok());
        let ready = prepare_snapshot_job(app, free, "snapshot-free".into(), false, false, permits)
            .await
            .unwrap();
        assert!(ready.is_some());
        drop(held);
    }

    #[tokio::test]
    async fn unpolled_snapshot_preparation_releases_process_admission() {
        let workspace = tempfile::tempdir().unwrap();
        let app = test_app_with_workspace(workspace.path()).await;
        let chat_id = Arc::<str>::from("mux-unpolled-preparation");
        let session = insert_test_session(&app, &chat_id).await;
        session
            .lock()
            .await
            .messages
            .push(ChatMessage::new("user".into(), "snapshot".into()));
        let (entered, release) = park_snapshot_sizing(&chat_id, 0);
        let preparations = Arc::new(Semaphore::new(1));
        let response_slots = Arc::new(Semaphore::new(1));
        let mut prepare = Box::pin(prepare_subscription_snapshot(
            &app,
            &session,
            &chat_id,
            true,
            false,
            &response_slots,
            preparations.clone(),
        ));
        assert!(futures::poll!(&mut prepare).is_pending());
        let timeout = std::time::Duration::from_secs(10);
        tokio::time::timeout(timeout, entered)
            .await
            .unwrap()
            .unwrap();
        assert!(preparations.try_acquire().is_err());
        assert!(response_slots.try_acquire().is_err());

        release.send(()).unwrap();
        let _process_slot = tokio::time::timeout(timeout, preparations.acquire())
            .await
            .expect("an unpolled response must not keep process-wide preparation slots")
            .unwrap();
        assert!(response_slots.try_acquire().is_err());
        drop(prepare);
        assert!(response_slots.try_acquire().is_ok());
    }

    #[tokio::test]
    async fn multiplex_live_sibling_progresses_during_initial_and_recovery_snapshot_sizing() {
        const LARGE: &str = "mux-sizing-chat";
        const SIBLING: &str = "mux-sizing-sibling";
        const INITIAL_SEQ: u64 = 9_007_199_254_740_993;
        let workspace = tempfile::tempdir().unwrap();
        let app = test_app_with_workspace(workspace.path()).await;
        let large = insert_test_session(&app, LARGE).await;
        let sibling = insert_test_session(&app, SIBLING).await;
        let make_message = |id: &str, content: String| {
            let mut message = ChatMessage::new("user".into(), content);
            message.message_id = id.into();
            message
        };
        let initial = vec![
            make_message(
                "oversized",
                "\"\n".repeat(SNAPSHOT_CHUNK_TARGET_BYTES / 4 + 1),
            ),
            make_message("anchored", "before edit".into()),
        ];
        {
            let mut session = large.lock().await;
            session.event_tx = broadcast::channel(1).0;
            session.event_seq = INITIAL_SEQ;
            session.messages = initial.clone();
        }
        let (entered, release) = park_snapshot_sizing(LARGE, INITIAL_SEQ);
        let params = HashMap::from([
            (
                "chat_ids".into(),
                serde_json::to_string(&[LARGE, SIBLING]).unwrap(),
            ),
            ("snapshot_chunks".into(), "1".into()),
            ("per_chat_close".into(), "1".into()),
        ]);
        let mut body = handle_v1_chats_subscribe_many(State(app), axum::extract::Query(params))
            .await
            .unwrap()
            .into_body();
        for event_type in ["snapshot", "snapshot_end"] {
            let frame = next_mux_frame(&mut body).await.unwrap();
            assert_eq!(frame["chat_id"], SIBLING);
            assert_eq!(frame["type"], event_type);
        }

        async fn after_entered(entered: tokio::sync::oneshot::Receiver<()>) {
            tokio::time::timeout(std::time::Duration::from_secs(10), entered)
                .await
                .expect("snapshot sizing must have started")
                .unwrap();
        }

        fn emit_started(session: &mut ChatSession, message_id: &str) {
            session.emit(ChatEvent::StreamStarted {
                message_id: message_id.into(),
            });
        }

        async fn expect_snapshot_frames(
            body: &mut Body,
            seq: u64,
            expected: &[ChatMessage],
            engine_instance_id: Option<&str>,
        ) {
            let seq = seq.to_string();
            let header = next_mux_frame(body).await.unwrap();
            assert_eq!(header["chat_id"], LARGE);
            assert_eq!(header["type"], "snapshot");
            assert_eq!(header["seq"], seq);
            assert_eq!(
                header.get("engine_instance_id"),
                engine_instance_id.map(serde_json::Value::from).as_ref()
            );
            assert_eq!(header["snapshot_chunked"], true);
            assert_eq!(header["messages"], json!([]));
            assert_eq!(header["message_count"], expected.len());
            assert_eq!(header["chunk_count"], 2);
            let mut actual = Vec::new();
            for chunk_index in 0..2 {
                let chunk = next_mux_frame(body).await.unwrap();
                assert_eq!(chunk["chat_id"], LARGE);
                assert_eq!(chunk["type"], "snapshot_chunk");
                assert_eq!(chunk["seq"], seq);
                assert!(chunk.get("engine_instance_id").is_none());
                assert_eq!(chunk["chunk_index"], chunk_index);
                assert_eq!(chunk["chunk_count"], 2);
                actual.extend(chunk["messages"].as_array().unwrap().iter().cloned());
            }
            assert_eq!(json!(actual), json!(expected));
            let end = next_mux_frame(body).await.unwrap();
            assert_eq!(
                end,
                json!({ "chat_id": LARGE, "type": "snapshot_end", "seq": seq,
                "chunk_count": 2, "message_count": expected.len() })
            );
        }

        let (frame, ()) = tokio::join!(next_mux_frame(&mut body), async {
            after_entered(entered).await;
            {
                let mut session = large.lock().await;
                session.messages[1].content = ChatContent::SimpleText("after edit".into());
                emit_started(&mut session, "queued-after-initial");
            }
            emit_started(&mut *sibling.lock().await, "during-initial-sizing");
        });
        assert_eq!(
            frame.unwrap(),
            json!({"chat_id": SIBLING, "type": "stream_started",
            "seq": "1", "message_id": "during-initial-sizing"})
        );
        release.send(()).unwrap();
        expect_snapshot_frames(
            &mut body,
            INITIAL_SEQ,
            &initial,
            Some(native_engine_identity()),
        )
        .await;
        assert_eq!(
            next_mux_frame(&mut body).await.unwrap(),
            json!({"chat_id": LARGE,
            "type": "stream_started", "seq": (INITIAL_SEQ + 1).to_string(),
            "message_id": "queued-after-initial"})
        );

        let (recovery_seq, recovered) = {
            let mut session = large.lock().await;
            session
                .messages
                .push(make_message("new", "added before recovery".into()));
            for id in ["discarded-1", "discarded-2", "discarded-3"] {
                emit_started(&mut session, id);
            }
            (session.event_seq, session.messages.clone())
        };
        let (entered, release) = park_snapshot_sizing(LARGE, recovery_seq);
        let (frame, ()) = tokio::join!(next_mux_frame(&mut body), async {
            after_entered(entered).await;
            emit_started(&mut *large.lock().await, "queued-after-recovery");
            emit_started(&mut *sibling.lock().await, "during-recovery-sizing");
        });
        assert_eq!(
            frame.unwrap(),
            json!({"chat_id": SIBLING, "type": "stream_started",
            "seq": "2", "message_id": "during-recovery-sizing"})
        );
        release.send(()).unwrap();
        expect_snapshot_frames(&mut body, recovery_seq, &recovered, None).await;
        assert_eq!(
            next_mux_frame(&mut body).await.unwrap(),
            json!({"chat_id": LARGE,
            "type": "stream_started", "seq": (recovery_seq + 1).to_string(),
            "message_id": "queued-after-recovery"})
        );
        drop(body);
        assert_eq!(large.lock().await.event_tx.receiver_count(), 0);
        assert_eq!(sibling.lock().await.event_tx.receiver_count(), 0);
    }

    #[tokio::test]
    async fn multiplex_ended_chat_closes_only_itself_and_body_reaches_eof() {
        let workspace = tempfile::tempdir().unwrap();
        let app = test_app_with_workspace(workspace.path()).await;
        let ending = insert_test_session(&app, "mux-ending").await;
        let staying = insert_test_session(&app, "mux-staying").await;
        let params = HashMap::from([
            ("chat_ids".into(), r#"["mux-ending","mux-staying"]"#.into()),
            ("per_chat_close".into(), "true".into()),
        ]);
        let mut body =
            handle_v1_chats_subscribe_many(State(app.clone()), axum::extract::Query(params))
                .await
                .unwrap()
                .into_body();

        let mut snapshots = std::collections::HashSet::new();
        while snapshots.len() < 2 {
            let frame = next_mux_frame(&mut body)
                .await
                .expect("snapshot before EOF");
            assert_eq!(frame["type"], "snapshot");
            snapshots.insert(frame["chat_id"].as_str().unwrap().to_string());
        }
        assert_eq!(staying.lock().await.event_tx.receiver_count(), 1);

        ending.lock().await.close_event_channel();
        let closed = next_mux_frame_after_bootstrap(&mut body)
            .await
            .expect("closed frame before EOF");
        assert_eq!(
            closed,
            json!({
                "chat_id": "mux-ending",
                "type": "subscription_closed",
                "reason": "ended",
                "retryable": true,
                "message": "chat subscription ended",
            })
        );

        let sender = staying.lock().await.event_tx.clone();
        sender
            .send(Arc::new(
                r#"{"chat_id":"mux-staying","seq":"1","type":"stream_started","message_id":"after-close"}"#.into(),
            ))
            .unwrap();
        let event = next_mux_frame_after_bootstrap(&mut body)
            .await
            .expect("sibling event after close");
        assert_eq!(event["chat_id"], "mux-staying");
        assert_eq!(event["type"], "stream_started");
        assert_eq!(event["message_id"], "after-close");

        assert_eq!(sender.receiver_count(), 1);
        drop(sender);
        staying.lock().await.close_event_channel();
        let mut closed_by_chat: HashMap<String, usize> = HashMap::new();
        closed_by_chat.insert("mux-ending".into(), 1);
        while let Some(frame) = next_mux_frame_after_bootstrap(&mut body).await {
            if frame["type"] == "subscription_closed" {
                assert_eq!(frame["reason"], "ended");
                *closed_by_chat
                    .entry(frame["chat_id"].as_str().unwrap().to_string())
                    .or_default() += 1;
            }
        }
        assert_eq!(
            closed_by_chat,
            HashMap::from([("mux-ending".into(), 1), ("mux-staying".into(), 1)])
        );
    }

    #[tokio::test]
    async fn multiplex_unavailable_chat_reports_retryability_without_ending_siblings() {
        let workspace = tempfile::tempdir().unwrap();
        let app = test_app_with_workspace(workspace.path()).await;
        let valid = insert_test_session(&app, "mux-valid").await;
        let subscribe_app = app.clone();
        let mut body = multiplex_chat_subscriptions(
            vec![
                "mux-client-error".to_string(),
                "mux-server-error".to_string(),
                "mux-valid".to_string(),
            ],
            true,
            move |id| {
                let app = subscribe_app.clone();
                async move {
                    match id.as_str() {
                        "mux-client-error" => Err(ScratchError::new(
                            StatusCode::NOT_FOUND,
                            "/home/user/secret/path token=abc".into(),
                        )),
                        "mux-server-error" => Err(ScratchError::new(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "/home/user/secret/path token=abc".into(),
                        )),
                        _ => {
                            let params = HashMap::from([("chat_id".to_string(), id)]);
                            handle_v1_chat_subscribe(State(app), axum::extract::Query(params)).await
                        }
                    }
                }
            },
        );

        let mut closed = HashMap::new();
        let mut valid_snapshot = false;
        while closed.len() < 2 || !valid_snapshot {
            let frame = next_mux_frame(&mut body).await.expect("frame before EOF");
            match frame["type"].as_str() {
                Some("snapshot") => {
                    assert_eq!(frame["chat_id"], "mux-valid");
                    valid_snapshot = true;
                }
                Some("subscription_closed") => {
                    assert_eq!(frame["reason"], "unavailable");
                    let message = frame["message"].as_str().unwrap();
                    assert!(!message.contains("/home") && !message.contains("token"));
                    assert!(message.chars().count() <= SUBSCRIPTION_CLOSED_MESSAGE_MAX_CHARS);
                    let previous = closed.insert(
                        frame["chat_id"].as_str().unwrap().to_string(),
                        frame["retryable"].as_bool().unwrap(),
                    );
                    assert!(previous.is_none(), "one closed frame per chat");
                }
                other => panic!("unexpected frame type {other:?}"),
            }
        }
        assert_eq!(
            closed,
            HashMap::from([
                ("mux-client-error".to_string(), false),
                ("mux-server-error".to_string(), true),
            ])
        );
        assert_eq!(valid.lock().await.event_tx.receiver_count(), 1);
        valid
            .lock()
            .await
            .event_tx
            .send(Arc::new(
                r#"{"chat_id":"mux-valid","seq":"1","type":"stream_started","message_id":"still-open"}"#.into(),
            ))
            .unwrap();
        let event = next_mux_frame_after_bootstrap(&mut body)
            .await
            .expect("valid chat keeps streaming");
        assert_eq!(event["message_id"], "still-open");
        valid.lock().await.close_event_channel();
        let mut after = Vec::new();
        while let Some(frame) = next_mux_frame_after_bootstrap(&mut body).await {
            after.push(frame);
        }
        assert_eq!(
            after,
            vec![json!({
                "chat_id": "mux-valid",
                "type": "subscription_closed",
                "reason": "ended",
                "retryable": true,
                "message": "chat subscription ended",
            })],
            "no further frame for the unavailable chats"
        );
    }

    #[test]
    fn subscription_retryability_follows_transient_statuses_and_open_refusals() {
        for (status, retryable) in [
            (StatusCode::REQUEST_TIMEOUT, true),
            (StatusCode::TOO_MANY_REQUESTS, true),
            (StatusCode::BAD_GATEWAY, true),
            (StatusCode::SERVICE_UNAVAILABLE, true),
            (StatusCode::GATEWAY_TIMEOUT, true),
            (StatusCode::BAD_REQUEST, false),
            (StatusCode::NOT_FOUND, false),
            (StatusCode::CONFLICT, false),
            (StatusCode::INTERNAL_SERVER_ERROR, false),
            (StatusCode::NOT_IMPLEMENTED, false),
        ] {
            assert_eq!(subscription_retryable(status), retryable, "{status}");
        }
        use crate::chat::session_runtime::SessionOpenError;
        for (error, retryable) in [
            (SessionOpenError::Closed, true),
            (SessionOpenError::Busy, true),
            (SessionOpenError::Failed("disk".into()), false),
        ] {
            let scratch: ScratchError = error.clone().into();
            let frame = subscription_unavailable_frame("chat", &scratch);
            let json: serde_json::Value = serde_json::from_str(
                frame
                    .strip_prefix("data: ")
                    .unwrap()
                    .trim_end_matches("\n\n"),
            )
            .unwrap();
            assert_eq!(json["retryable"], retryable, "{error:?}");
        }
    }

    #[tokio::test]
    async fn multiplex_body_reaches_eof_when_every_chat_is_unavailable() {
        let mut body = multiplex_chat_subscriptions(
            vec!["mux-a".to_string(), "mux-b".to_string()],
            true,
            |_| async { Err(ScratchError::new(StatusCode::BAD_REQUEST, "bad".into())) },
        );
        let mut chats = Vec::new();
        while let Some(frame) = next_mux_frame(&mut body).await {
            assert_eq!(frame["type"], "subscription_closed");
            assert_eq!(frame["retryable"], false);
            chats.push(frame["chat_id"].as_str().unwrap().to_string());
        }
        chats.sort();
        assert_eq!(chats, vec!["mux-a".to_string(), "mux-b".to_string()]);
    }

    async fn next_mux_item_after_heartbeats(
        body: &mut Body,
    ) -> Option<Result<hyper::body::Bytes, hyper::Error>> {
        use hyper::body::HttpBody;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                match body.data().await {
                    Some(Ok(bytes)) => {
                        let heartbeat = std::str::from_utf8(&bytes)
                            .ok()
                            .and_then(|text| text.strip_prefix(": hb "))
                            .and_then(|text| text.strip_suffix("\n\n"))
                            .and_then(|timestamp| timestamp.parse::<i64>().ok());
                        assert!(
                            heartbeat.is_some(),
                            "unexpected multiplexed chunk: {bytes:?}"
                        );
                    }
                    item => return item,
                }
            }
        })
        .await
        .expect("ended chat must surface")
    }

    #[tokio::test]
    async fn multiplex_legacy_abort_after_ready_sibling_heartbeat() {
        let (release, ended) = tokio::sync::oneshot::channel::<()>();
        let ending = Body::wrap_stream(futures::stream::unfold(ended, |ended| async move {
            ended.await.unwrap();
            None::<(Result<&'static str, std::convert::Infallible>, _)>
        }));
        let sibling = Body::wrap_stream(async_stream::stream! {
            yield Ok::<_, std::convert::Infallible>(": hb 123\n\n");
            release.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        let bodies = std::sync::Mutex::new(HashMap::from([
            ("ending".to_string(), ending),
            ("sibling".to_string(), sibling),
        ]));
        let mut body =
            multiplex_chat_subscriptions(vec!["ending".into(), "sibling".into()], false, |id| {
                let body = bodies.lock().unwrap().remove(&id).unwrap();
                async move { Ok(Response::new(body)) }
            });
        let item = next_mux_item_after_heartbeats(&mut body).await;
        assert!(
            matches!(item, Some(Err(_))),
            "legacy clients see an aborted body, not a close frame"
        );
    }

    #[tokio::test]
    async fn multiplex_without_per_chat_close_aborts_on_ended_or_unavailable_chat() {
        use hyper::body::HttpBody;
        let workspace = tempfile::tempdir().unwrap();
        let app = test_app_with_workspace(workspace.path()).await;
        let ending = insert_test_session(&app, "legacy-ending").await;
        let _staying = insert_test_session(&app, "legacy-staying").await;
        let params = HashMap::from([(
            "chat_ids".into(),
            r#"["legacy-ending","legacy-staying"]"#.into(),
        )]);
        let mut body =
            handle_v1_chats_subscribe_many(State(app.clone()), axum::extract::Query(params))
                .await
                .unwrap()
                .into_body();
        let mut snapshots = 0;
        while snapshots < 2 {
            let frame = next_mux_frame(&mut body).await.expect("snapshot");
            assert_eq!(frame["type"], "snapshot");
            snapshots += 1;
        }
        ending.lock().await.close_event_channel();
        let item = next_mux_item_after_heartbeats(&mut body).await;
        assert!(
            matches!(item, Some(Err(_))),
            "legacy clients see an aborted body, not a close frame"
        );

        let mut body = multiplex_chat_subscriptions(
            vec!["legacy-unavailable".to_string()],
            false,
            |_| async { Err(ScratchError::new(StatusCode::NOT_FOUND, "gone".into())) },
        );
        let item = tokio::time::timeout(std::time::Duration::from_secs(10), body.data())
            .await
            .expect("preparation failure must surface");
        assert!(matches!(item, Some(Err(_))));
    }

    #[tokio::test]
    async fn companion_http_settings_cannot_remove_source_binding() {
        let workspace = tempfile::tempdir().unwrap();
        let app = test_app_with_workspace(workspace.path()).await;
        let chat_id = "companion-http-guard";
        let mut session = ChatSession::new(chat_id.into());
        session.thread.mode = "no_tools".into();
        session.thread.tool_use = "none".into();
        session.thread.buddy_meta = Some(crate::chat::types::BuddyThreadMeta {
            is_buddy_chat: true,
            buddy_chat_kind: "companion".into(),
            workflow_id: None,
            source_chat_id: Some("source-chat".into()),
            source_project: Some(workspace.path().to_string_lossy().into_owned()),
            source_created_at: Some("source-origin".into()),
        });
        let before = serde_json::to_value(&session.thread).unwrap();
        let session = Arc::new(tokio::sync::Mutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.into(), session.clone());
        let response = handle_v1_chat_command(
            State(app),
            Path(chat_id.into()),
            serde_json::to_vec(&json!({
                "client_request_id": "replace-binding",
                "type": "set_params",
                "patch": {"mode": "agent", "tool_use": "agent", "buddy_meta": null}
            }))
            .unwrap()
            .into(),
        )
        .await;
        assert_eq!(response.unwrap_err().status_code, StatusCode::FORBIDDEN);
        let session = session.lock().await;
        assert_eq!(serde_json::to_value(&session.thread).unwrap(), before);
        assert!(session.command_queue.is_empty());
    }

    #[tokio::test]
    async fn finished_buddy_workflow_refuses_follow_ups_that_would_reuse_its_approvals() {
        let workspace = tempfile::tempdir().unwrap();
        let app = test_app_with_workspace(workspace.path()).await;
        let chat_id = "buddy-workflow-follow-up";
        let mut session = ChatSession::new(chat_id.into());
        session.thread.mode = "buddy".into();
        session.thread.tool_use = "buddy_speak,buddy_runtime_event".into();
        session.thread.autonomous_no_confirm = true;
        session.thread.buddy_meta = Some(crate::chat::types::BuddyThreadMeta {
            is_buddy_chat: true,
            buddy_chat_kind: "system".into(),
            workflow_id: Some("buddy_daily_digest".into()),
            source_chat_id: None,
            source_project: Some(workspace.path().to_string_lossy().into_owned()),
            source_created_at: None,
        });
        let before = serde_json::to_value(&session.thread).unwrap();
        let revision = session.settings_revision();
        let session = Arc::new(tokio::sync::Mutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.into(), session.clone());
        for body in [
            json!({"type": "user_message", "client_request_id": "follow-up", "content": "Clean up the stale branches"}),
            json!({"type": "set_params", "client_request_id": "settings", "patch": {"mode": "agent"}}),
            json!({
                "type": "set_params_versioned", "client_request_id": "versioned-settings",
                "mutation": {"expected_revision": revision, "mutation_id": uuid::Uuid::new_v4(), "patch": {"mode": "agent", "tool_use": "agent"}},
            }),
            json!({"type": "regenerate", "client_request_id": "regenerate"}),
        ] {
            let status = match handle_v1_chat_command(
                State(app.clone()),
                Path(chat_id.into()),
                serde_json::to_vec(&body).unwrap().into(),
            )
            .await
            {
                Ok(response) => response.status(),
                Err(error) => error.status_code,
            };
            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        }
        let session = session.lock().await;
        assert_eq!(serde_json::to_value(&session.thread).unwrap(), before);
        assert!(session.command_queue.is_empty());
        assert!(session.messages.is_empty());
    }

    #[tokio::test]
    async fn delivery_command_edits_bypass_busy_processor() {
        let workspace = tempfile::tempdir().unwrap();
        let app = test_app_with_workspace(workspace.path()).await;
        let chat_id = "live-delivery-edit";
        let session = Arc::new(tokio::sync::Mutex::new(ChatSession::new(chat_id.into())));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.into(), session.clone());
        session.lock().await.start_stream().unwrap();
        let delivery = PendingDelivery::with_id(
            "live",
            vec![ChatMessage::new("user".into(), "notice".into())],
            PushMode::Append,
            "test",
            false,
        );
        for command in [
            ChatCommand::DeliverMessages {
                delivery,
            },
            ChatCommand::UpdatePendingDelivery {
                delivery_id: "live".into(),
                push: Some(PushMode::Preempt),
                cancel: false,
            },
        ] {
            let request = CommandRequest {
                author: None,
                native_approval_guard: None,
                supervision_guard: None,
                client_request_id: uuid::Uuid::new_v4().to_string(),
                priority: false,
                command,
            };
            let response = handle_v1_chat_command(
                State(app.clone()),
                Path(chat_id.into()),
                serde_json::to_vec(&request).unwrap().into(),
            )
            .await
            .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
        let session = session.lock().await;
        assert!(session.command_queue.is_empty());
        assert!(session.pending_deliveries.is_empty());
        assert!(session.draft_message.is_none());
    }

    #[tokio::test]
    async fn python_commands_bypass_busy_processor_with_errors() {
        let workspace = tempfile::tempdir().unwrap();
        let app = test_app_with_workspace(workspace.path()).await;
        let chat_id = "python-command-stub";
        let session = insert_test_session(&app, chat_id).await;
        for state in [SessionState::Generating, SessionState::ExecutingTools] {
            session.lock().await.set_runtime_state(state, None);
            for command in [
                ChatCommand::PythonApprovalDecision {
                    request_id: "approval".into(),
                    decision: refact_chat_api::PythonApprovalDecisionKind::Deny,
                },
                ChatCommand::PythonRunControl {
                    tool_call_id: "python".into(),
                    action: refact_chat_api::PythonRunControlAction::Stop,
                },
            ] {
                let request = CommandRequest {
                    author: None,
                    native_approval_guard: None,
                    supervision_guard: None,
                    client_request_id: uuid::Uuid::new_v4().to_string(),
                    priority: false,
                    command,
                };
                let response = handle_v1_chat_command(
                    State(app.clone()),
                    Path(chat_id.into()),
                    serde_json::to_vec(&request).unwrap().into(),
                )
                .await
                .unwrap();
                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                let session = session.lock().await;
                assert!(session.command_queue.is_empty());
                assert_eq!(session.runtime.state, state);
                assert!(session.messages.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn pausing_stopping_and_clearing_a_goal_cancel_its_waiting_retry() {
        use refact_core::recovery::{RecoveryPolicy, RecoveryState};
        let workspace = tempfile::tempdir().unwrap();
        let app = test_app_with_workspace(workspace.path()).await;
        for action in ["pause", "stop", "clear"] {
            let session = insert_test_session(&app, action).await;
            {
                let mut live = session.lock().await;
                live.install_goal("agent", "Ship safely", true, Default::default());
                // The queue stays with the turn that waits for its retry.
                live.queue_processor_running.store(true, Ordering::SeqCst);
                let waiting = json!({
                    "operation_id": "op", "run_id": "run", "revision": 1, "state": "waiting",
                    "policy": RecoveryPolicy::default(), "policy_source": "global",
                    "manual": false, "retries_used": 1, "attempts": [],
                    "latest_error": {"category": "Network", "title": "Unavailable",
                        "explanation": "Unavailable", "suggested_action": "Retry",
                        "is_retryable": true, "raw_error": "offline"},
                });
                live.update_recovery(Some(serde_json::from_value(waiting).unwrap()));
            }
            let command =
                json!({"type": "goal_control", "action": action, "client_request_id": action});
            let response = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                handle_v1_chat_command(
                    State(app.clone()),
                    Path(action.into()),
                    command.to_string().into(),
                ),
            )
            .await
            .expect("the command does not wait for the turn")
            .unwrap();
            assert_eq!(response.status(), StatusCode::ACCEPTED, "{action}");
            let live = session.lock().await;
            let recovery = live.runtime.recovery.as_ref().unwrap();
            assert_eq!(recovery.state, RecoveryState::Cancelled, "{action}");
        }
    }

    #[tokio::test]
    async fn abort_command_clears_and_persists_running_wait_tool_call() {
        let workspace = tempfile::tempdir().unwrap();
        let app = test_app_with_workspace(workspace.path()).await;
        let chat_id = "abort-running-sleep";
        let session_arc = Arc::new(tokio::sync::Mutex::new(ChatSession::new(
            chat_id.to_string(),
        )));
        let mut events = {
            let mut session = session_arc.lock().await;
            session.set_runtime_state(SessionState::ExecutingTools, None);
            session.messages.push(ChatMessage::new(
                "user".to_string(),
                "Wait briefly".to_string(),
            ));
            session.messages.push(ChatMessage {
                message_id: "assistant-with-sleep".to_string(),
                role: "assistant".to_string(),
                content: ChatContent::SimpleText("Waiting briefly.".to_string()),
                tool_calls: Some(vec![ChatToolCall {
                    id: "sleep-call".to_string(),
                    index: Some(0),
                    tool_type: "function".to_string(),
                    function: ChatToolFunction {
                        name: "wait".to_string(),
                        arguments: json!({
                            "target": {"kind": "duration", "duration_ms": 30_000},
                            "description": "Wait briefly",
                        })
                        .to_string(),
                    },
                    extra_content: None,
                    started_at_ms: None,
                    completed_at_ms: None,
                }]),
                ..Default::default()
            });
            session.subscribe()
        };
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        let path = crate::chat::trajectories::snapshot_target_path(
            app.gcx.clone(),
            chat_id,
            None,
            false,
            Some(chat_id),
            None,
        )
        .await
        .unwrap();
        let writer =
            crate::chat::persistence::source_lock(&path.with_extension("trajectory.lock")).unwrap();
        let request = CommandRequest {
            author: None,
            native_approval_guard: None,
            supervision_guard: None,
            client_request_id: "wake-up-request".to_string(),
            priority: false,
            command: ChatCommand::Abort {},
        };
        let body = hyper::body::Bytes::from(serde_json::to_vec(&request).unwrap());

        let response = handle_v1_chat_command(State(app.clone()), Path(chat_id.to_string()), body)
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let session = session_arc.lock().await;
        assert_eq!(session.runtime.state, SessionState::Idle);
        assert_eq!(
            session.messages[1].tool_calls.as_ref().unwrap()[0].id,
            "sleep-call"
        );
        assert_eq!(session.messages[2].tool_call_id, "sleep-call");
        assert_eq!(session.messages[2].tool_failed, Some(true));
        assert!(session.trajectory_dirty);
        assert!(!path.exists());
        drop(session);

        let mut saw_sleep_cancelled = false;
        while let Ok(json) = events.try_recv() {
            let envelope: EventEnvelope = serde_json::from_str(&json).unwrap();
            if let ChatEvent::MessageAdded {
                message,
                index: 2,
            } = envelope.event
            {
                saw_sleep_cancelled |=
                    message.tool_call_id == "sleep-call" && message.tool_failed == Some(true);
            }
        }
        assert!(saw_sleep_cancelled);

        drop(writer);
        crate::chat::trajectories::wait_live_writer_for_test(&app, &session_arc).await;
        let trajectory_path = workspace
            .path()
            .join(".refact")
            .join("trajectories")
            .join(chat_id)
            .join(format!("{chat_id}.json"));
        let trajectory: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(trajectory_path).await.unwrap())
                .unwrap();
        assert_eq!(
            trajectory["messages"][1]["tool_calls"][0]["id"],
            "sleep-call"
        );
        assert_eq!(trajectory["messages"][2]["tool_call_id"], "sleep-call");
        assert_eq!(trajectory["messages"][2]["tool_failed"], true);
    }

    #[tokio::test]
    async fn cancel_queued_command_clears_queue_wait_timestamp() {
        let workspace = tempfile::tempdir().unwrap();
        let app = test_app_with_workspace(workspace.path()).await;
        let chat_id = "cancel-queued";
        let session_arc = Arc::new(tokio::sync::Mutex::new(ChatSession::new(
            chat_id.to_string(),
        )));
        {
            let mut session = session_arc.lock().await;
            session.command_queue.push_back(CommandRequest {
                author: None,
                native_approval_guard: None,
                supervision_guard: None,
                client_request_id: "queued-request".to_string(),
                priority: false,
                command: ChatCommand::Regenerate {},
            });
            session
                .command_enqueued_at
                .insert("queued-request".to_string(), Instant::now());
        }
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        let response = handle_v1_chat_cancel_queued(
            State(app),
            Path((chat_id.to_string(), "queued-request".to_string())),
            Default::default(),
        )
        .await
        .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let session = session_arc.lock().await;
        assert!(session.command_queue.is_empty());
        assert!(session.command_enqueued_at.is_empty());
    }

    #[tokio::test]
    async fn reprioritize_queued_multimodal_command_preserves_payload_and_timestamp() {
        let workspace = tempfile::tempdir().unwrap();
        let app = test_app_with_workspace(workspace.path()).await;
        let chat_id = "reprioritize-queued";
        let session_arc = Arc::new(tokio::sync::Mutex::new(ChatSession::new(
            chat_id.to_string(),
        )));
        let enqueued_at = Instant::now();
        {
            let mut session = session_arc.lock().await;
            session.command_queue.push_back(CommandRequest {
                author: None,
                native_approval_guard: None,
                supervision_guard: None,
                client_request_id: "priority-first".to_string(),
                priority: true,
                command: ChatCommand::Regenerate {},
            });
            session.command_queue.push_back(CommandRequest {
                author: None,
                native_approval_guard: None,
                supervision_guard: None,
                client_request_id: "normal-last".to_string(),
                priority: false,
                command: ChatCommand::Regenerate {},
            });
            session.command_queue.push_back(CommandRequest {
                author: None,
                native_approval_guard: None,
                supervision_guard: None,
                client_request_id: "multimodal".to_string(),
                priority: false,
                command: ChatCommand::UserMessage {
                    content: json!([
                        {"type": "text", "text": "describe this"},
                        {"type": "image_url", "image_url": {"url": "data:image/png;base64,image"}}
                    ]),
                    attachments: vec![json!({"name": "diagram.png", "mime": "image/png"})],
                    context_files: vec![
                        json!({"file_name": "notes.md", "file_content": "context"}),
                    ],
                    suppress_auto_enrichment: true,
                    client_message_id: None,
                    app_context_ids: Vec::new(),
                },
            });
            session
                .command_enqueued_at
                .insert("multimodal".to_string(), enqueued_at);
        }
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        let response = handle_v1_chat_reprioritize_queued(
            State(app.clone()),
            Path((chat_id.to_string(), "multimodal".to_string())),
            hyper::body::Bytes::from(r#"{"priority":true}"#),
        )
        .await
        .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let session = session_arc.lock().await;
        assert_eq!(
            session
                .command_queue
                .iter()
                .map(|request| request.client_request_id.as_str())
                .collect::<Vec<_>>(),
            vec!["priority-first", "multimodal", "normal-last"]
        );
        let request = &session.command_queue[1];
        assert!(request.priority);
        match &request.command {
            ChatCommand::UserMessage {
                content,
                attachments,
                context_files,
                suppress_auto_enrichment,
                client_message_id,
                ..
            } => {
                assert_eq!(content[0], json!({"type": "text", "text": "describe this"}));
                assert_eq!(content[1]["type"], "image_url");
                assert_eq!(
                    content[1]["image_url"]["url"],
                    "data:image/png;base64,image"
                );
                assert_eq!(
                    attachments,
                    &vec![json!({"name": "diagram.png", "mime": "image/png"})]
                );
                assert_eq!(
                    context_files,
                    &vec![json!({"file_name": "notes.md", "file_content": "context"})]
                );
                assert!(*suppress_auto_enrichment);
                assert_eq!(client_message_id, &None);
            }
            command => panic!("expected user message, got {command:?}"),
        }
        assert_eq!(
            session.command_enqueued_at.get("multimodal"),
            Some(&enqueued_at)
        );
        drop(session);

        let response = handle_v1_chat_reprioritize_queued(
            State(app.clone()),
            Path((chat_id.to_string(), "multimodal".to_string())),
            hyper::body::Bytes::from(r#"{"priority":false}"#),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let session = session_arc.lock().await;
        assert_eq!(
            session
                .command_queue
                .iter()
                .map(|request| request.client_request_id.as_str())
                .collect::<Vec<_>>(),
            vec!["priority-first", "normal-last", "multimodal"]
        );
        assert!(!session.command_queue[2].priority);
        assert_eq!(
            session.command_enqueued_at.get("multimodal"),
            Some(&enqueued_at)
        );
        drop(session);

        let response = handle_v1_chat_reprioritize_queued(
            State(app.clone()),
            Path((chat_id.to_string(), "missing".to_string())),
            hyper::body::Bytes::from(r#"{"priority":false}"#),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let unknown_chat_id = "missing-chat".to_string();
        let response = handle_v1_chat_reprioritize_queued(
            State(app.clone()),
            Path((unknown_chat_id.clone(), "missing".to_string())),
            hyper::body::Bytes::from(r#"{"priority":false}"#),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(!app
            .chat
            .sessions
            .read()
            .await
            .contains_key(&unknown_chat_id));
    }
}

#[cfg(test)]
mod anchor_precheck_tests {
    use super::*;
    use crate::chat::collaboration::history::{test_locks, LOCKED_CODE};
    use serde_json::json;

    #[tokio::test]
    async fn destructive_commands_on_a_locked_message_conflict_before_enqueue() {
        let root = tempfile::tempdir().unwrap();
        let app = test_app_with_workspace(root.path()).await;
        let chat_id = uuid::Uuid::new_v4().to_string();
        let mut live = ChatSession::new(chat_id.clone());
        for (id, role) in [("u1", "user"), ("a1", "assistant"), ("u2", "user")] {
            live.add_message(ChatMessage {
                message_id: id.into(),
                ..ChatMessage::new(role.into(), format!("{id} text"))
            });
        }
        live.queue_processor_running.store(true, Ordering::SeqCst);
        let session = Arc::new(tokio::sync::Mutex::new(live));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.clone(), session.clone());
        test_locks::set(&chat_id, ["a1"]);
        let before = serde_json::to_value(&session.lock().await.messages).unwrap();
        let send = |body: serde_json::Value| {
            let app = app.clone();
            let chat_id = chat_id.clone();
            async move {
                handle_v1_chat_command(
                    State(app),
                    Path(chat_id),
                    serde_json::to_vec(&body).unwrap().into(),
                )
                .await
                .unwrap()
            }
        };
        for body in [
            json!({"type":"update_message","client_request_id":"edit","message_id":"a1","content":"x"}),
            json!({"type":"remove_message","client_request_id":"remove","message_id":"a1"}),
            json!({"type":"retry_from_index","client_request_id":"retry","index":0,"content":"x"}),
            json!({"type":"update_message","client_request_id":"regenerate","message_id":"u1","content":"x","regenerate":true}),
        ] {
            let response = send(body.clone()).await;
            assert_eq!(response.status(), StatusCode::CONFLICT, "{body}");
            let payload: serde_json::Value =
                serde_json::from_slice(&hyper::body::to_bytes(response.into_body()).await.unwrap())
                    .unwrap();
            assert_eq!(payload["code"], LOCKED_CODE, "{payload}");
            assert_eq!(payload["message_id"], "a1");
            assert!(session.lock().await.command_queue.is_empty());
        }
        assert_eq!(
            serde_json::to_value(&session.lock().await.messages).unwrap(),
            before
        );

        let response = send(json!({
            "type":"update_message","client_request_id":"edit-other","message_id":"u2","content":"x",
        }))
        .await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert_eq!(session.lock().await.command_queue.len(), 1);
    }
}
