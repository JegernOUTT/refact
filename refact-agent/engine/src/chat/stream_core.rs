#[cfg(test)]
#[path = "claude_cloud_tests.rs"]
mod claude_cloud_tests;
#[cfg(test)]
#[path = "stream_core_retry_boundary_tests.rs"]
mod retry_boundary_tests;
#[cfg(test)]
#[path = "stream_core_versioned_settings_tests.rs"]
mod versioned_settings_tests;

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(test)]
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};
use futures::{FutureExt, SinkExt, StreamExt};
use eventsource_stream::Eventsource;
use serde_json::{json, Value};
use tokio_tungstenite::connect_async_tls_with_config;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use crate::app_state::AppState;
use crate::call_validation::ChatUsage;
use crate::caps::BaseModelRecord;
use crate::chat::diagnostics::safe_provider_error_diagnostic;
use crate::chat::perf_diagnostics::{self, PerfComponent, PerfOutcome};
use crate::llm::{LlmRequest, LlmStreamDelta, WireFormat, get_adapter, safe_truncate};
use crate::llm::adapter::{AdapterSettings, HttpParts, StreamParseError};
use crate::privacy::filename_filter;
use crate::providers::ProviderRegistry;
use crate::providers::xai_oauth::{XAIOAuthProvider, XAIQuotaRequestAuth};
use refact_chat_api::TurnProgressStage;
use refact_providers::{ProviderDispatchAuthority, ProviderDispatchSnapshot};

use super::openai_codex_ws::{
    CodexWebSocketConnection, OpenAICodexWebSocketResponseTracker, OpenAICodexWebSocketSession,
};
use super::handlers::instant_settings::{
    capture_provider_scope, verify_provider_request, verify_provider_retry, with_provider_scope,
};
use super::generation::ProviderGovernance;
use super::types::{ChatSession, DeltaOp};
use super::retry_policy::{classify_llm_error_for_retry, should_retry_llm_error, RetryDecision};
use super::openai_merge::ToolCallAccumulator;

lazy_static::lazy_static! {
    static ref OPENAI_CODEX_UNBOUND_WEBSOCKET_SESSIONS:
        tokio::sync::Mutex<HashMap<String, OpenAICodexWebSocketSession>> =
        tokio::sync::Mutex::new(HashMap::new());
}

const DEFAULT_OPENAI_CODEX_WEBSOCKET_THREAD_STACK_BYTES: usize = 32 * 1024 * 1024;
const MIN_OPENAI_CODEX_WEBSOCKET_THREAD_STACK_MB: usize = 8;
const MAX_OPENAI_CODEX_WEBSOCKET_THREAD_STACK_MB: usize = 512;

fn stack_mb_to_bytes_clamped(value: Option<&str>, default_bytes: usize) -> usize {
    value
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .map(|mb| {
            mb.clamp(
                MIN_OPENAI_CODEX_WEBSOCKET_THREAD_STACK_MB,
                MAX_OPENAI_CODEX_WEBSOCKET_THREAD_STACK_MB,
            ) * 1024
                * 1024
        })
        .unwrap_or(default_bytes)
}

fn openai_codex_websocket_thread_stack_bytes() -> usize {
    stack_mb_to_bytes_clamped(
        std::env::var("REFACT_OPENAI_CODEX_WS_STACK_MB")
            .ok()
            .as_deref(),
        DEFAULT_OPENAI_CODEX_WEBSOCKET_THREAD_STACK_BYTES,
    )
}

fn merge_usage(existing: Option<ChatUsage>, incoming: ChatUsage) -> ChatUsage {
    match existing {
        None => incoming,
        Some(prev) => {
            let prev_cache_read = prev.cache_read_tokens.unwrap_or(0);
            let incoming_cache_read = incoming.cache_read_tokens.unwrap_or(0);
            let cache_read_increased = incoming_cache_read > prev_cache_read;

            let merged_cache_creation =
                match (prev.cache_creation_tokens, incoming.cache_creation_tokens) {
                    (Some(a), Some(b)) => Some(std::cmp::max(a, b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
            let merged_cache_read = match (prev.cache_read_tokens, incoming.cache_read_tokens) {
                (Some(a), Some(b)) => Some(std::cmp::max(a, b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };

            let merged_prompt_tokens = if cache_read_increased {
                incoming.prompt_tokens
            } else if prev.prompt_tokens == 0 && incoming.prompt_tokens > 0 {
                incoming.prompt_tokens
            } else {
                std::cmp::max(prev.prompt_tokens, incoming.prompt_tokens)
            };

            let merged_completion =
                std::cmp::max(prev.completion_tokens, incoming.completion_tokens);

            let merged_metering = match (prev.metering_usd, incoming.metering_usd) {
                (_, Some(b)) => Some(b),
                (Some(a), None) => Some(a),
                (None, None) => None,
            };

            let merged_total = merged_prompt_tokens
                + merged_completion
                + merged_cache_creation.unwrap_or(0)
                + merged_cache_read.unwrap_or(0);

            ChatUsage {
                prompt_tokens: merged_prompt_tokens,
                completion_tokens: merged_completion,
                total_tokens: merged_total,
                cache_creation_tokens: merged_cache_creation,
                cache_read_tokens: merged_cache_read,
                metering_usd: merged_metering,
            }
        }
    }
}

#[derive(Clone)]
pub struct StreamRunParams {
    pub llm_request: LlmRequest,
    pub model_rec: BaseModelRecord,
    pub chat_id: Option<String>,
    pub allow_websocket: bool,
    pub abort_flag: Option<Arc<AtomicBool>>,
    pub abort_token: Option<tokio_util::sync::CancellationToken>,
    pub supports_tools: bool,
    pub supports_reasoning: bool,
    pub reasoning_type: Option<String>,
    pub supports_temperature: bool,
    pub recovery_budget: Option<Arc<refact_core::recovery::RecoveryBudget>>,
    pub goal_run: Option<Arc<super::generation::GoalStreamExecution>>,
}

#[derive(Clone, Debug)]
pub struct LlmStreamError {
    pub message: String,
    pub partial_output_emitted: bool,
    scoped_refusal: bool,
    pre_handoff_code: Option<super::notifications::RecoveryCode>,
    pub(super) context_overflow_source: Option<super::generation::ContextOverflowSource>,
}

impl LlmStreamError {
    pub(crate) fn new(message: impl Into<String>, partial_output_emitted: bool) -> Self {
        Self {
            message: message.into(),
            partial_output_emitted,
            scoped_refusal: false,
            pre_handoff_code: None,
            context_overflow_source: None,
        }
    }

    pub(crate) fn scoped_refusal(message: String) -> Self {
        Self {
            scoped_refusal: true,
            ..Self::new(message, false)
        }
    }

    pub(super) fn before_handoff(
        code: super::notifications::RecoveryCode,
        message: &'static str,
    ) -> Self {
        Self {
            pre_handoff_code: Some(code),
            ..Self::new(message, false)
        }
    }

    pub(super) fn chat_recovery(
        &self,
    ) -> Option<(
        super::notifications::RecoveryCode,
        super::notifications::DeliveryState,
        &'static str,
    )> {
        use super::notifications::{DeliveryState, RecoveryCode};
        let (code, message) = if let Some(code) = self.pre_handoff_code {
            (
                code,
                match code {
                    RecoveryCode::ProviderUnavailable => {
                        "Reply did not start because its selected provider or model is unavailable."
                    }
                    _ => "Reply did not start because its configuration or authority changed.",
                },
            )
        } else {
            match self.message.as_str() {
                PROVIDER_CHANGED
                | BEARER_SUPERSEDED
                | super::generation::PREAMBLE_SCOPE_CHANGED
                | super::handlers::instant_settings::SETTINGS_DISPATCH_REFUSED => (
                    RecoveryCode::AuthorityChanged,
                    "The reply could not start under the current configuration or authority.",
                ),
                MODEL_GONE | "Provider registry closed" => (
                    RecoveryCode::ProviderUnavailable,
                    "The selected provider or model is unavailable.",
                ),
                super::generation::UNGOVERNED_DISPATCH => (
                    RecoveryCode::PreambleUnavailable,
                    "The reply did not include its governing instructions.",
                ),
                _ => return None,
            }
        };
        Some((
            code,
            if self.partial_output_emitted {
                DeliveryState::Delivered
            } else {
                DeliveryState::KnownUnsent
            },
            message,
        ))
    }

    pub(crate) fn retry_after_ms(&self) -> u64 {
        self.message
            .split_once(" [retry_after_ms=")
            .and_then(|(_, value)| value.strip_suffix(']'))
            .and_then(|value| value.parse().ok())
            .unwrap_or(0)
    }

    pub fn retry_decision(&self) -> RetryDecision {
        classify_llm_error_for_retry(&self.message)
    }

    pub(crate) fn permits_automatic_retry(&self) -> bool {
        !self.partial_output_emitted
            && self.chat_recovery().is_none()
            && !self.scoped_refusal
            && !matches!(
                self.message.as_str(),
                DELIVERY_UNKNOWN | GOAL_RUN_SEND_REFUSED | GOAL_RUN_PRIVACY_REFUSED
            )
            && !filename_filter::is_refusal(&self.message)
            && !self.retry_decision().is_user_cancelled()
    }

    pub fn should_retry(&self, attempt: usize, abort: &AtomicBool) -> bool {
        if !self.permits_automatic_retry() {
            return false;
        }
        should_retry_llm_error(&self.message, attempt, abort)
    }
}

impl std::fmt::Display for LlmStreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.message.fmt(f)
    }
}

impl std::error::Error for LlmStreamError {}

impl std::ops::Deref for LlmStreamError {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.message
    }
}

impl From<LlmStreamError> for String {
    fn from(error: LlmStreamError) -> Self {
        error.message
    }
}

impl From<String> for LlmStreamError {
    fn from(message: String) -> Self {
        Self::new(message, false)
    }
}

pub(super) async fn wait_for_abort_signal(
    cancellation: Option<tokio_util::sync::CancellationToken>,
) {
    if let Some(cancellation) = cancellation {
        cancellation.cancelled().await;
    } else {
        std::future::pending::<()>().await;
    }
}

async fn wait_for_recovery_stop(
    budget: Option<Arc<refact_core::recovery::RecoveryBudget>>,
) -> String {
    match budget {
        Some(budget) => budget.stopped().await,
        None => std::future::pending::<String>().await,
    }
}

fn abort_requested(abort_flag: Option<&Arc<AtomicBool>>) -> bool {
    abort_flag.is_some_and(|flag| flag.load(Ordering::SeqCst))
}

pub(crate) const ABORT_ERROR_MESSAGE: &str = "Aborted";

fn reserve_model_send(
    budget: Option<&Arc<refact_core::recovery::RecoveryBudget>>,
) -> Result<(), String> {
    match budget {
        Some(budget) => budget.reserve_send().map(|_| ()),
        None => Ok(()),
    }
}

type LlmHttpAttemptResponse = (reqwest::Response, Option<XaiQuotaOrigin>);
type XaiQuotaSource<'a> = (&'a tokio::sync::RwLock<ProviderRegistry>, &'a str);

#[cfg(test)]
tokio::task_local! {
    static HTTP_ATTEMPT_HOOK: tests::HttpAttemptHook;
    static CONNECT_EXECUTIONS: Arc<AtomicU64>;
    /// Holds a send between a connect failure and its one resend.
    static CONNECT_RETRY_GATE: (
        tokio::sync::mpsc::UnboundedSender<()>,
        tokio_util::sync::CancellationToken,
    );
}

async fn send_llm_http_request(
    client: &reqwest::Client,
    url: &str,
    headers: reqwest::header::HeaderMap,
    body: hyper::body::Bytes,
    wire_format: WireFormat,
    abort_flag: Option<Arc<AtomicBool>>,
    abort_token: Option<tokio_util::sync::CancellationToken>,
    progress: Option<&StreamProgress>,
    quota_source: Option<XaiQuotaSource<'_>>,
    header_deadline: Option<Duration>,
) -> Result<LlmHttpAttemptResponse, String> {
    let mut request = build_llm_http_request(client, url, headers, body, wire_format)
        .map_err(|error| format!("LLM request failed: {error}"))?;
    let rotated = tokio::select! {
        biased;
        _ = wait_for_abort_signal(abort_token.clone()) => return Err(ABORT_ERROR_MESSAGE.to_owned()),
        admitted = admit_model_send(progress, abort_flag.as_ref()) => admitted?,
    };
    if let Some(bearer) = &rotated {
        set_bearer_authorization_header(request.headers_mut(), bearer)?;
    }
    let quota_origin = quota_source.and_then(|(registry, instance_id)| {
        // Passive sampling must not delay the send behind a config writer.
        let registry = registry.try_read().ok()?;
        xai_quota_request_origin(&registry, instance_id, &request)
    });
    tokio::select! {
        result = with_response_header_deadline(header_deadline, async {
            if let Some(progress) = progress { progress.mark_timing(super::request_timing::Stage::ProviderSend); }
            #[cfg(test)]
            if let Ok(hook) = HTTP_ATTEMPT_HOOK.try_with(Clone::clone) {
                let (release, response) = tokio::sync::oneshot::channel();
                assert!(
                    hook.send((request, release)).is_ok(),
                    "HTTP attempt receiver closed"
                );
                return Ok(response.await.expect("HTTP attempt response dropped"));
            }
            let retry = request.try_clone();
            #[cfg(test)]
            let _ = CONNECT_EXECUTIONS.try_with(|counter| counter.fetch_add(1, Ordering::SeqCst));
            let mut response = client.execute(request).await;
            if response.as_ref().is_err_and(reqwest::Error::is_connect) {
                if let Some(mut retry) = retry {
                    #[cfg(test)]
                    if let Ok((entered, release)) = CONNECT_RETRY_GATE.try_with(Clone::clone) {
                        let _ = entered.send(());
                        release.cancelled().await;
                    }
                    invalidate_count_handoff();
                    let rebound =
                        admit_model_resend(abort_flag.as_ref(), rotated.as_deref()).await?;
                    if let Some(bearer) = rebound {
                        set_bearer_authorization_header(retry.headers_mut(), &bearer)?;
                    }
                    #[cfg(test)]
                    let _ = CONNECT_EXECUTIONS.try_with(|counter| counter.fetch_add(1, Ordering::SeqCst));
                    response = client.execute(retry).await;
                }
            }
            response.map_err(transport_request_error)
        }) => result.map(|response| (response, quota_origin)),
        _ = wait_for_abort_signal(abort_token) => Err(ABORT_ERROR_MESSAGE.to_string()),
    }
}

fn build_llm_http_request(
    client: &reqwest::Client,
    url: &str,
    mut headers: reqwest::header::HeaderMap,
    body: hyper::body::Bytes,
    wire_format: WireFormat,
) -> Result<reqwest::Request, reqwest::Error> {
    let accept = match wire_format {
        WireFormat::OllamaNative => "application/x-ndjson",
        _ => "text/event-stream",
    };
    headers.entry(reqwest::header::CONTENT_TYPE).or_insert(
        reqwest::header::HeaderValue::from_static("application/json"),
    );
    // A bearer the adapter wrote is as secret as one the send binds later.
    if let Some(authorization) = headers.get_mut(reqwest::header::AUTHORIZATION) {
        authorization.set_sensitive(true);
    }
    client
        .post(url)
        .headers(headers)
        .header(reqwest::header::ACCEPT, accept)
        .body(body)
        .build()
}

pub(crate) const DELIVERY_UNKNOWN: &str = "Provider delivery is unknown; generation interrupted";
pub(super) const INCOMPLETE_STREAM: &str =
    "LLM stream ended unexpectedly without completion signal";

fn durable_prompt_handoff() -> bool {
    REQUEST_FENCE
        .try_with(|fence| {
            fence
                .as_ref()
                .is_some_and(|fence| fence.goal_run.is_some() || fence.governance.is_some())
        })
        .unwrap_or(false)
}

fn lost_prompt_response(durable: bool, error: impl Into<String>) -> String {
    if durable {
        DELIVERY_UNKNOWN.into()
    } else {
        error.into()
    }
}

tokio::task_local! {
    /// Reconstruction may try smaller inputs or other models after a refusal, but not
    /// after an accepted or possibly accepted prompt loses its reply.
    pub(crate) static RECONSTRUCTION_DELIVERY_FENCE: ();
}

fn reconstruction_delivery_fenced() -> bool {
    RECONSTRUCTION_DELIVERY_FENCE.try_with(|_| ()).is_ok()
}

/// A Codex failure after the prompt frame was written: a transport loss, or a frame that
/// cannot be read. Once the provider answered the frame delivery is unknown for every
/// send; before that it is unknown for scoped and durable sends, as
/// [`after_prompt_handoff`] treats HTTP sends. Failures before the frame is written never
/// come here and keep their retry handling, and so does a provider's explicit refusal.
fn codex_frame_lost(response_started: bool, error: impl Into<String>) -> String {
    if response_started {
        DELIVERY_UNKNOWN.into()
    } else {
        after_prompt_handoff(error)
    }
}

fn after_prompt_handoff(error: impl Into<String>) -> String {
    lost_prompt_response(
        capture_provider_scope().is_some()
            || durable_prompt_handoff()
            || reconstruction_delivery_fenced(),
        error,
    )
}

fn transport_request_error(error: reqwest::Error) -> String {
    let before_send = error.is_connect() || error.is_builder();
    let message = format!("LLM request failed: {}", error.without_url());
    if before_send {
        message
    } else {
        after_prompt_handoff(message)
    }
}

fn llm_http_response_header_timeout_message(timeout: Duration) -> String {
    after_prompt_handoff(format!(
        "LLM HTTP SSE response header timeout after {}s",
        timeout.as_secs()
    ))
}

async fn with_response_header_deadline<T>(
    timeout: Option<Duration>,
    send: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    match timeout {
        Some(timeout) => tokio::time::timeout(timeout, send)
            .await
            .map_err(|_| llm_http_response_header_timeout_message(timeout))?,
        None => send.await,
    }
}

async fn send_llm_http_stream_attempts(
    prepared: &PreparedLlmStreamRequest,
    params: &StreamRunParams,
    headers: reqwest::header::HeaderMap,
    progress: Option<&StreamProgress>,
    quota_source: Option<XaiQuotaSource<'_>>,
) -> Result<LlmHttpAttemptResponse, String> {
    send_llm_http_request(
        &prepared.client,
        &prepared.http_parts.url,
        headers,
        prepared.http_body.clone(),
        prepared.wire_format,
        params.abort_flag.clone(),
        params.abort_token.clone(),
        progress,
        quota_source,
        prepared.header_deadline,
    )
    .await
}

fn should_commit_cache_guard_after_http_success(status: reqwest::StatusCode, text: &str) -> bool {
    if status.is_success() {
        return true;
    }
    !matches!(
        classify_llm_error_for_retry(&format_llm_error_body(&format!("{}", status), text, None)),
        RetryDecision::Retry { .. } | RetryDecision::ContextLimit { .. }
    )
}

fn openai_codex_instance_id(model_rec: &BaseModelRecord) -> Option<&str> {
    let (provider_name, _) = model_rec.id.split_once('/')?;
    (model_rec.endpoint.contains("chatgpt.com/backend-api")
        && (provider_name == "openai_codex"
            || model_rec
                .extra_headers
                .get(crate::caps::caps::MODEL_BASE_PROVIDER_HEADER)
                .is_some_and(|base_provider| base_provider == "openai_codex")))
    .then_some(provider_name)
}

fn apply_opencode_session_headers(
    model: &BaseModelRecord,
    chat_id: Option<&str>,
    parts: &mut HttpParts,
) {
    let instance = model.id.split_once('/').map(|(instance, _)| instance);
    let base_provider = model
        .extra_headers
        .get(crate::caps::caps::MODEL_BASE_PROVIDER_HEADER);
    if base_provider.map(String::as_str).or(instance) != Some("opencode") {
        return;
    }
    let Ok(url) = url::Url::parse(&parts.url) else {
        return;
    };
    if url.scheme() != "https"
        || url.host_str() != Some("opencode.ai")
        || url.port_or_known_default() != Some(443)
        || !(url.path().starts_with("/zen/go/") || url.path().starts_with("/inference/go/"))
    {
        return;
    }
    let Some(chat_id) = chat_id.filter(|id| !id.is_empty()) else {
        return;
    };
    use sha2::Digest;
    let session_id = hex::encode(sha2::Sha256::digest(format!(
        "refact-opencode:{}:{chat_id}",
        instance.unwrap_or_default()
    )));
    parts.headers.insert(
        "x-opencode-session",
        reqwest::header::HeaderValue::from_str(&session_id)
            .expect("hex digest is a valid header value"),
    );
    parts.headers.insert(
        reqwest::header::USER_AGENT,
        reqwest::header::HeaderValue::from_static(concat!(
            "refact-lsp/",
            env!("CARGO_PKG_VERSION")
        )),
    );
}

fn is_claude_console_oauth(config: &refact_core::claude_backend::ClaudeTransportConfig) -> bool {
    config.backend == refact_core::claude_backend::ClaudeBackend::Anthropic
        && config.auth_type == refact_core::claude_backend::ClaudeAuthType::Oauth
}

#[cfg(test)]
fn claude_code_instance_id(model_rec: &BaseModelRecord) -> Option<&str> {
    if let Some(value) = model_rec
        .extra_headers
        .get(refact_core::claude_backend::CLAUDE_TRANSPORT_HEADER)
    {
        let config =
            serde_json::from_str::<refact_core::claude_backend::ClaudeTransportConfig>(value)
                .ok()?;
        if !is_claude_console_oauth(&config) {
            return None;
        }
    }
    let (provider_name, _) = model_rec.id.split_once('/')?;
    (model_rec.wire_format == crate::llm::WireFormat::AnthropicMessages
        && (provider_name == "claude_code"
            || model_rec
                .extra_headers
                .get(crate::caps::caps::MODEL_BASE_PROVIDER_HEADER)
                .is_some_and(|base_provider| base_provider == "claude_code")))
    .then_some(provider_name)
}

fn xai_oauth_instance_id(model_rec: &BaseModelRecord) -> Option<&str> {
    let (provider_name, _) = model_rec.id.split_once('/')?;
    (provider_name == "xai_oauth"
        || model_rec
            .extra_headers
            .get(crate::caps::caps::MODEL_BASE_PROVIDER_HEADER)
            .is_some_and(|base_provider| base_provider == "xai_oauth"))
    .then_some(provider_name)
}

fn is_litellm_model(model_rec: &BaseModelRecord) -> bool {
    model_rec
        .id
        .split_once('/')
        .is_some_and(|(provider_name, _)| provider_name == "litellm")
        || model_rec
            .extra_headers
            .get(crate::caps::caps::MODEL_BASE_PROVIDER_HEADER)
            .is_some_and(|base_provider| base_provider == "litellm")
}

fn xai_rate_limit_headers(headers: &reqwest::header::HeaderMap) -> HashMap<String, String> {
    XAIOAuthProvider::filter_rate_limit_headers(
        headers
            .iter()
            .filter_map(|(name, value)| value.to_str().ok().map(|value| (name.as_str(), value))),
    )
}

async fn capture_litellm_response_headers(
    app: &AppState,
    model_rec: &BaseModelRecord,
    url: &str,
    bearer: &str,
    headers: &reqwest::header::HeaderMap,
) {
    if !is_litellm_model(model_rec) {
        return;
    }
    let Some((instance, model)) = model_rec.id.split_once('/') else {
        return;
    };
    let provider = {
        let Ok(registry) = app.model.providers.try_read() else {
            return;
        };
        registry
            .get(instance)
            .filter(|provider| provider.base_provider_name() == "litellm")
            .and_then(|provider| {
                provider
                    .as_any()
                    .downcast_ref::<crate::providers::litellm::LiteLLMProvider>()
            })
            .cloned()
    };
    let Some(provider) = provider else { return };
    let Ok(base) = provider.validated_base_url() else {
        return;
    };
    if provider
        .extra_headers
        .iter()
        .any(|(name, value)| model_rec.extra_headers.get(name) != Some(value))
    {
        return;
    }
    if !["/v1/chat/completions", "/v1/responses", "/v1/completions"]
        .iter()
        .any(|path| url == format!("{base}{path}"))
    {
        return;
    }
    if bearer != model_rec.api_key && model_rec.credential.is_none() {
        return;
    }
    crate::providers::litellm_observed::capture(
        &app.gcx.config_dir,
        instance,
        crate::providers::litellm_observed::identity(&base, bearer, &provider.extra_headers),
        model,
        headers,
    );
}

struct XaiQuotaOrigin {
    instance_id: String,
    revision: u64,
    auth: XAIQuotaRequestAuth,
}

fn xai_quota_request_origin(
    registry: &ProviderRegistry,
    instance_id: &str,
    request: &reqwest::Request,
) -> Option<XaiQuotaOrigin> {
    let revision = *registry.instance_revisions().get(instance_id)?;
    let provider = registry
        .get(instance_id)?
        .as_any()
        .downcast_ref::<XAIOAuthProvider>()?;
    Some(XaiQuotaOrigin {
        instance_id: instance_id.to_owned(),
        revision,
        auth: provider.quota_request_auth(request)?,
    })
}

async fn capture_xai_oauth_rate_limit_headers(
    registry: &tokio::sync::RwLock<ProviderRegistry>,
    origin: Option<XaiQuotaOrigin>,
    response_url: &reqwest::Url,
    headers: &reqwest::header::HeaderMap,
) {
    let Some(origin) = origin else {
        return;
    };
    if !XAIOAuthProvider::is_quota_destination(response_url) {
        return;
    }
    let rate_limit_headers = xai_rate_limit_headers(headers);
    if rate_limit_headers.is_empty() {
        return;
    }

    let captured = {
        let Ok(registry) = registry.try_read() else {
            return;
        };
        if registry.instance_revisions().get(&origin.instance_id) != Some(&origin.revision) {
            return;
        }
        registry
            .get(&origin.instance_id)
            .and_then(|provider| provider.as_any().downcast_ref::<XAIOAuthProvider>())
            .is_some_and(|provider| {
                provider.capture_rate_limit_headers(&origin.auth, &rate_limit_headers)
            })
    };
    if captured {
        tracing::debug!(
            provider = origin.instance_id,
            "captured xAI quota response headers"
        );
    }
}

pub(super) fn is_openai_codex_chatgpt_backend(model_rec: &BaseModelRecord) -> bool {
    openai_codex_instance_id(model_rec).is_some()
}

fn llm_http_header_deadline(model_rec: &BaseModelRecord, endpoint: &str) -> Option<Duration> {
    use crate::providers::llm_http_retry::{
        LLM_HTTP_HEADER_RETRY_ENABLED_HEADER, LLM_HTTP_HEADER_RETRY_TIMEOUT_SECONDS_DEFAULT,
        LLM_HTTP_HEADER_RETRY_TIMEOUT_SECONDS_HEADER,
    };
    let headers = &model_rec.extra_headers;
    if headers
        .get(LLM_HTTP_HEADER_RETRY_ENABLED_HEADER)
        .is_some_and(|value| value.eq_ignore_ascii_case("false") || value == "0")
    {
        return None;
    }
    if let Some(seconds) = headers
        .get(LLM_HTTP_HEADER_RETRY_TIMEOUT_SECONDS_HEADER)
        .and_then(|value| value.parse::<u64>().ok())
    {
        return (seconds != 0).then(|| Duration::from_secs(seconds));
    }
    fn local_v4(ip: std::net::Ipv4Addr) -> bool {
        ip.is_loopback() || ip.is_unspecified() || ip.is_private() || ip.is_link_local()
    }
    let local = reqwest::Url::parse(endpoint)
        .ok()
        .is_some_and(|url| match url.host() {
            Some(url::Host::Ipv4(ip)) => local_v4(ip),
            Some(url::Host::Ipv6(ip)) => {
                ip.is_loopback()
                    || ip.is_unique_local()
                    || ip.is_unicast_link_local()
                    || ip.to_ipv4_mapped().is_some_and(local_v4)
            }
            Some(url::Host::Domain(name)) => {
                let name = name.trim_end_matches('.');
                matches!(name, "localhost" | "host.docker.internal") || name.ends_with(".local")
            }
            None => false,
        });
    (!local).then(|| Duration::from_secs(LLM_HTTP_HEADER_RETRY_TIMEOUT_SECONDS_DEFAULT))
}

fn openai_codex_websocket_auth_rejection_status(error: &str) -> Option<reqwest::StatusCode> {
    for (status, description) in [
        (reqwest::StatusCode::UNAUTHORIZED, "401 Unauthorized"),
        (reqwest::StatusCode::FORBIDDEN, "403 Forbidden"),
    ] {
        if error.starts_with(&format!(
            "LLM error ({description}): OpenAI Codex WebSocket handshake rejected"
        )) || error
            .strip_prefix(&format!(
                "OpenAI Codex WebSocket error status={}",
                status.as_u16()
            ))
            .is_some_and(|rest| rest.starts_with(':') || rest.starts_with(" code="))
        {
            return Some(status);
        }
    }
    None
}

fn set_bearer_authorization_header(
    headers: &mut reqwest::header::HeaderMap,
    access_token: &str,
) -> Result<(), String> {
    headers.insert(reqwest::header::AUTHORIZATION, bearer_header(access_token)?);
    Ok(())
}

#[derive(Default, Clone)]
pub struct ChoiceFinal {
    pub content: String,
    pub raw_content: String,
    pub reasoning: String,
    pub thinking_blocks: Vec<serde_json::Value>,
    pub tool_calls_raw: Vec<serde_json::Value>,
    pub citations: Vec<serde_json::Value>,
    pub server_content_blocks: Vec<serde_json::Value>,
    pub extra: serde_json::Map<String, serde_json::Value>,
    pub finish_reason: Option<String>,
    pub usage: Option<ChatUsage>,
}

pub trait StreamCollector: Send {
    fn on_activity(&mut self) {}
    fn on_delta_ops(&mut self, choice_idx: usize, ops: Vec<DeltaOp>);
    fn on_usage(&mut self, usage: &ChatUsage);
    fn on_finish(&mut self, choice_idx: usize, finish_reason: Option<String>);
}

fn has_visible_output(ops: &[DeltaOp]) -> bool {
    ops.iter().any(|op| match op {
        DeltaOp::AppendContent {
            text,
        }
        | DeltaOp::AppendReasoning {
            text,
        }
        | DeltaOp::SetReasoning {
            text,
        } => !text.is_empty(),
        DeltaOp::SetToolCalls {
            tool_calls,
        } => !tool_calls.is_empty(),
        _ => false,
    })
}

fn qualifies_idle_progress(ops: &[DeltaOp]) -> bool {
    ops.iter().any(|op| match op {
        DeltaOp::AppendContent {
            text,
        }
        | DeltaOp::AppendReasoning {
            text,
        }
        | DeltaOp::SetReasoning {
            text,
        } => !text.trim().is_empty(),
        DeltaOp::SetToolCalls {
            tool_calls,
        } => !tool_calls.is_empty(),
        _ => false,
    })
}

enum CollectorReplayEvent {
    DeltaOps(usize, Vec<DeltaOp>),
    Usage(ChatUsage),
    Finish(usize, Option<String>),
}

impl CollectorReplayEvent {
    fn apply(self, collector: &mut impl StreamCollector) -> bool {
        match self {
            Self::DeltaOps(choice_idx, ops) => {
                let has_output = has_visible_output(&ops);
                collector.on_delta_ops(choice_idx, ops);
                has_output
            }
            Self::Usage(usage) => {
                collector.on_usage(&usage);
                false
            }
            Self::Finish(choice_idx, finish_reason) => {
                collector.on_finish(choice_idx, finish_reason);
                false
            }
        }
    }
}

#[cfg(test)]
#[derive(Default)]
struct ReplayCollector {
    events: Vec<CollectorReplayEvent>,
    activity: Option<Arc<AtomicBool>>,
}

#[cfg(test)]
impl ReplayCollector {
    fn replay<C: StreamCollector>(self, collector: &mut C) {
        for event in self.events {
            event.apply(collector);
        }
    }
}

#[cfg(test)]
impl StreamCollector for ReplayCollector {
    fn on_activity(&mut self) {
        if let Some(activity) = &self.activity {
            activity.store(true, Ordering::SeqCst);
        }
    }

    fn on_delta_ops(&mut self, choice_idx: usize, ops: Vec<DeltaOp>) {
        self.events
            .push(CollectorReplayEvent::DeltaOps(choice_idx, ops));
    }

    fn on_usage(&mut self, usage: &ChatUsage) {
        self.events.push(CollectorReplayEvent::Usage(usage.clone()));
    }

    fn on_finish(&mut self, choice_idx: usize, finish_reason: Option<String>) {
        self.events
            .push(CollectorReplayEvent::Finish(choice_idx, finish_reason));
    }
}

struct PartialOutputCollector<'a, C: StreamCollector> {
    collector: &'a mut C,
    partial_output_emitted: &'a mut bool,
    made_progress: bool,
}

impl<C: StreamCollector> StreamCollector for PartialOutputCollector<'_, C> {
    fn on_activity(&mut self) {
        self.collector.on_activity();
    }

    fn on_delta_ops(&mut self, choice_idx: usize, ops: Vec<DeltaOp>) {
        if has_visible_output(&ops) {
            *self.partial_output_emitted = true;
            self.made_progress |= qualifies_idle_progress(&ops);
        }
        self.collector.on_delta_ops(choice_idx, ops);
    }

    fn on_usage(&mut self, usage: &ChatUsage) {
        self.collector.on_usage(usage);
    }

    fn on_finish(&mut self, choice_idx: usize, finish_reason: Option<String>) {
        self.collector.on_finish(choice_idx, finish_reason);
    }
}

const FUNCTION_CALLS_OPEN_TAG: &str = "<function_calls>";
const FUNCTION_CALLS_CLOSE_TAG: &str = "</function_calls>";

fn find_function_calls_close_tag(text: &str) -> Option<usize> {
    text.find(FUNCTION_CALLS_CLOSE_TAG)
}

fn json_value_size_estimate(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::Null => 4,
        serde_json::Value::Bool(_) => 5,
        serde_json::Value::Number(_) => 8,
        serde_json::Value::String(text) => text.len().saturating_add(2),
        serde_json::Value::Array(items) => items
            .iter()
            .map(json_value_size_estimate)
            .fold(2usize, |acc, size| {
                acc.saturating_add(size).saturating_add(1)
            }),
        serde_json::Value::Object(map) => map.iter().fold(2usize, |acc, (key, value)| {
            acc.saturating_add(key.len())
                .saturating_add(4)
                .saturating_add(json_value_size_estimate(value))
        }),
    }
}

fn split_with_partial_literal_suffix<'a>(text: &'a str, tag: &str) -> (&'a str, &'a str) {
    let max_len = tag.len().saturating_sub(1).min(text.len());
    for len in (1..=max_len).rev() {
        let suffix_start = text.len() - len;
        if !text.is_char_boundary(suffix_start) {
            continue;
        }
        let suffix = &text[suffix_start..];
        if tag.starts_with(suffix) {
            return (&text[..suffix_start], suffix);
        }
    }
    (text, "")
}

fn route_append_content_without_function_calls(
    acc: &mut ChoiceAccumulator,
    ops: &mut Vec<DeltaOp>,
    incoming_text: String,
    block_index: Option<u64>,
) {
    if !acc.inside_function_calls_tag
        && acc.pending_function_calls_parse.is_empty()
        && !incoming_text.contains('<')
    {
        handle_append_content_delta(acc, ops, incoming_text, block_index);
        return;
    }

    acc.pending_function_calls_parse.push_str(&incoming_text);

    loop {
        if acc.inside_function_calls_tag {
            if let Some(close_idx) =
                find_function_calls_close_tag(&acc.pending_function_calls_parse)
            {
                let drain_until = close_idx + FUNCTION_CALLS_CLOSE_TAG.len();
                acc.function_calls_xml_raw
                    .push_str(&acc.pending_function_calls_parse[..drain_until]);
                acc.pending_function_calls_parse.drain(..drain_until);
                acc.inside_function_calls_tag = false;
                continue;
            }
            let (_, keep) = split_with_partial_literal_suffix(
                &acc.pending_function_calls_parse,
                FUNCTION_CALLS_CLOSE_TAG,
            );
            let consumed_len = acc.pending_function_calls_parse.len() - keep.len();
            acc.function_calls_xml_raw
                .push_str(&acc.pending_function_calls_parse[..consumed_len]);
            acc.pending_function_calls_parse = keep.to_string();
            break;
        }

        if let Some(open_idx) = acc
            .pending_function_calls_parse
            .find(FUNCTION_CALLS_OPEN_TAG)
        {
            let content_text = acc.pending_function_calls_parse[..open_idx].to_string();
            handle_append_content_delta(acc, ops, content_text, block_index);
            let drain_until = open_idx + FUNCTION_CALLS_OPEN_TAG.len();
            acc.function_calls_xml_raw
                .push_str(&acc.pending_function_calls_parse[open_idx..drain_until]);
            acc.pending_function_calls_parse.drain(..drain_until);
            acc.inside_function_calls_tag = true;
            continue;
        }

        let (emit, keep) = split_with_partial_literal_suffix(
            &acc.pending_function_calls_parse,
            FUNCTION_CALLS_OPEN_TAG,
        );
        let content_text = emit.to_string();
        acc.pending_function_calls_parse = keep.to_string();
        handle_append_content_delta(acc, ops, content_text, block_index);
        break;
    }
}

fn flush_pending_function_calls_parse(acc: &mut ChoiceAccumulator, ops: &mut Vec<DeltaOp>) {
    if acc.pending_function_calls_parse.is_empty() {
        return;
    }

    let pending = std::mem::take(&mut acc.pending_function_calls_parse);
    if acc.inside_function_calls_tag {
        acc.function_calls_xml_raw.push_str(&pending);
        return;
    }
    handle_append_content_delta(acc, ops, pending, None);
}

const THINK_OPEN_TAG: &str = "<think>";
const THINK_CLOSE_TAG: &str = "</think>";

fn find_ascii_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    for (idx, _) in haystack.match_indices('<') {
        if idx + needle.len() > haystack.len() {
            continue;
        }
        if let Some(candidate) = haystack.get(idx..idx + needle.len()) {
            if candidate.eq_ignore_ascii_case(needle) {
                return Some(idx);
            }
        }
    }
    None
}

fn split_with_partial_tag_suffix<'a>(text: &'a str, tag: &str) -> (&'a str, &'a str) {
    if let Some(last_lt) = text.rfind('<') {
        let suffix = &text[last_lt..];
        if suffix.len() < tag.len() {
            if let Some(tag_prefix) = tag.get(..suffix.len()) {
                if suffix.eq_ignore_ascii_case(tag_prefix) {
                    return (&text[..last_lt], suffix);
                }
            }
        }
    }
    (text, "")
}

fn push_content_delta(
    acc: &mut ChoiceAccumulator,
    ops: &mut Vec<DeltaOp>,
    text: String,
    block_index: Option<u64>,
) {
    if text.is_empty() {
        return;
    }
    acc.content.push_str(&text);
    if let Some(idx) = block_index {
        acc.content_per_block
            .entry(idx)
            .or_default()
            .push_str(&text);
    }
    ops.push(DeltaOp::AppendContent {
        text,
    });
}

fn push_reasoning_delta(
    acc: &mut ChoiceAccumulator,
    ops: &mut Vec<DeltaOp>,
    text: String,
    block_index: Option<u64>,
) {
    if text.is_empty() {
        return;
    }
    acc.reasoning.push_str(&text);
    if let Some(idx) = block_index {
        acc.reasoning_per_block
            .entry(idx)
            .or_default()
            .push_str(&text);
    }
    ops.push(DeltaOp::AppendReasoning {
        text,
    });
}

fn joined_keyed_reasoning(acc: &ChoiceAccumulator) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for key in &acc.reasoning_key_order {
        if let Some(text) = acc.reasoning_per_key.get(key) {
            if text.is_empty() {
                continue;
            }

            let mut insert_at = parts.len();
            let mut part_index = 0;
            let mut covered = false;
            while part_index < parts.len() {
                let existing = parts[part_index];
                if existing == text || existing.starts_with(text.as_str()) {
                    covered = true;
                    break;
                }
                if text.starts_with(existing) {
                    insert_at = insert_at.min(part_index);
                    parts.remove(part_index);
                    continue;
                }
                part_index += 1;
            }
            if covered {
                continue;
            }
            parts.insert(insert_at.min(parts.len()), text.as_str());
        }
    }
    parts.join("\n\n")
}

fn push_keyed_reasoning_delta(
    acc: &mut ChoiceAccumulator,
    ops: &mut Vec<DeltaOp>,
    text: String,
    reasoning_key: String,
) {
    if text.is_empty() {
        return;
    }
    if acc.reasoning_key_finalized.get(&reasoning_key).copied() == Some(true) {
        return;
    }
    if !acc.reasoning_per_key.contains_key(&reasoning_key) {
        acc.reasoning_key_order.push(reasoning_key.clone());
    }
    acc.reasoning_per_key
        .entry(reasoning_key)
        .or_default()
        .push_str(&text);
    let joined = joined_keyed_reasoning(acc);
    acc.reasoning = joined.clone();
    ops.push(DeltaOp::SetReasoning {
        text: joined,
    });
}

fn finalize_keyed_reasoning(
    acc: &mut ChoiceAccumulator,
    ops: &mut Vec<DeltaOp>,
    text: String,
    reasoning_key: String,
) {
    if text.is_empty() {
        return;
    }
    if acc.reasoning_key_finalized.get(&reasoning_key).copied() == Some(true)
        && acc
            .reasoning_per_key
            .get(&reasoning_key)
            .map(|s| s.as_str())
            == Some(text.as_str())
    {
        return;
    }
    if !acc.reasoning_per_key.contains_key(&reasoning_key) {
        acc.reasoning_key_order.push(reasoning_key.clone());
    }
    acc.reasoning_per_key.insert(reasoning_key.clone(), text);
    acc.reasoning_key_finalized.insert(reasoning_key, true);
    let joined = joined_keyed_reasoning(acc);
    acc.reasoning = joined.clone();
    ops.push(DeltaOp::SetReasoning {
        text: joined,
    });
}

fn route_append_content_with_think_tags(
    acc: &mut ChoiceAccumulator,
    ops: &mut Vec<DeltaOp>,
    incoming_text: String,
    block_index: Option<u64>,
) {
    if !acc.inside_think_tag && acc.pending_think_parse.is_empty() && !incoming_text.contains('<') {
        push_content_delta(acc, ops, incoming_text, block_index);
        return;
    }

    acc.pending_think_parse.push_str(&incoming_text);

    loop {
        if acc.inside_think_tag {
            if let Some(close_idx) =
                find_ascii_case_insensitive(&acc.pending_think_parse, THINK_CLOSE_TAG)
            {
                let reasoning_text = acc.pending_think_parse[..close_idx].to_string();
                push_reasoning_delta(acc, ops, reasoning_text, block_index);
                let drain_until = close_idx + THINK_CLOSE_TAG.len();
                acc.pending_think_parse.drain(..drain_until);
                acc.inside_think_tag = false;
                continue;
            }

            let (emit, keep) =
                split_with_partial_tag_suffix(&acc.pending_think_parse, THINK_CLOSE_TAG);
            let reasoning_text = emit.to_string();
            let keep_text = keep.to_string();
            push_reasoning_delta(acc, ops, reasoning_text, block_index);
            acc.pending_think_parse = keep_text;
            break;
        }

        if let Some(open_idx) =
            find_ascii_case_insensitive(&acc.pending_think_parse, THINK_OPEN_TAG)
        {
            let content_text = acc.pending_think_parse[..open_idx].to_string();
            push_content_delta(acc, ops, content_text, block_index);
            let drain_until = open_idx + THINK_OPEN_TAG.len();
            acc.pending_think_parse.drain(..drain_until);
            acc.inside_think_tag = true;
            continue;
        }

        let (emit, keep) = split_with_partial_tag_suffix(&acc.pending_think_parse, THINK_OPEN_TAG);
        let content_text = emit.to_string();
        let keep_text = keep.to_string();
        push_content_delta(acc, ops, content_text, block_index);
        acc.pending_think_parse = keep_text;
        break;
    }
}

fn flush_pending_think_parse(acc: &mut ChoiceAccumulator, ops: &mut Vec<DeltaOp>) {
    if acc.pending_think_parse.is_empty() {
        return;
    }

    let pending = std::mem::take(&mut acc.pending_think_parse);
    if acc.inside_think_tag {
        push_reasoning_delta(acc, ops, pending, None);
    } else {
        push_content_delta(acc, ops, pending, None);
    }
}

fn handle_append_content_delta(
    acc: &mut ChoiceAccumulator,
    ops: &mut Vec<DeltaOp>,
    text: String,
    block_index: Option<u64>,
) {
    if block_index.is_some() {
        flush_pending_think_parse(acc, ops);
        push_content_delta(acc, ops, text, block_index);
    } else {
        route_append_content_with_think_tags(acc, ops, text, block_index);
    }
}

#[derive(Debug)]
enum StreamEventFailure {
    Framing(String),
    Event(String),
}

impl StreamEventFailure {
    fn into_message(self) -> String {
        match self {
            Self::Framing(message) | Self::Event(message) => message,
        }
    }

    fn native_message(self, delivery_ambiguous: bool) -> String {
        match self {
            Self::Framing(message) => {
                lost_prompt_response(delivery_ambiguous, safe_provider_error_diagnostic(&message))
            }
            Self::Event(message) => message,
        }
    }
}

fn process_stream_event_data<C: StreamCollector>(
    adapter: &dyn crate::llm::adapter::LlmWireAdapter,
    auth_token: &str,
    data: &str,
    accumulators: &mut [ChoiceAccumulator],
    collector: &mut C,
    malformed_is_fatal: bool,
) -> Result<bool, String> {
    process_stream_event_data_classified(
        adapter,
        auth_token,
        data,
        accumulators,
        collector,
        malformed_is_fatal,
    )
    .map_err(StreamEventFailure::into_message)
}

fn process_stream_event_data_classified<C: StreamCollector>(
    adapter: &dyn crate::llm::adapter::LlmWireAdapter,
    auth_token: &str,
    data: &str,
    accumulators: &mut [ChoiceAccumulator],
    collector: &mut C,
    malformed_is_fatal: bool,
) -> Result<bool, StreamEventFailure> {
    let deltas = match adapter.parse_stream_chunk_with_context(data, &accumulators[0].extra) {
        Ok(d) => d,
        Err(StreamParseError::Skip) => return Ok(false),
        Err(StreamParseError::MalformedChunk(e)) if malformed_is_fatal => {
            return Err(StreamEventFailure::Framing(format!(
                "Malformed stream chunk: {e}"
            )));
        }
        Err(StreamParseError::MalformedChunk(e)) => {
            tracing::warn!("Malformed stream chunk: {}", e);
            return Ok(false);
        }
        Err(StreamParseError::FatalError(e)) => {
            if let Ok(event) = serde_json::from_str::<Value>(data) {
                if stream_error_has_rate_limit_status(&event) {
                    return Err(StreamEventFailure::Event(format!(
                        "LLM error (429 Too Many Requests): {e}"
                    )));
                }
            }
            return Err(StreamEventFailure::Event(format!("LLM error: {e}")));
        }
    };

    apply_stream_event_deltas(deltas, auth_token, accumulators, collector)
        .map_err(StreamEventFailure::Event)
}

fn apply_stream_event_deltas<C: StreamCollector>(
    deltas: Vec<LlmStreamDelta>,
    auth_token: &str,
    accumulators: &mut [ChoiceAccumulator],
    collector: &mut C,
) -> Result<bool, String> {
    let acc = &mut accumulators[0];
    let mut ops = Vec::new();
    let mut stream_done = false;

    for delta in deltas {
        match delta {
            LlmStreamDelta::Activity => collector.on_activity(),
            LlmStreamDelta::AppendContent {
                text,
                block_index,
            } => {
                route_append_content_without_function_calls(acc, &mut ops, text, block_index);
            }
            LlmStreamDelta::AppendResponsesText {
                text,
            } => {
                acc.responses_streamed_text.push_str(&text);
                route_append_content_without_function_calls(acc, &mut ops, text, None);
            }
            LlmStreamDelta::FinalizeResponsesText {
                text,
            } => {
                if let Some(suffix) = text.strip_prefix(acc.responses_streamed_text.as_str()) {
                    if !suffix.is_empty() {
                        route_append_content_without_function_calls(
                            acc,
                            &mut ops,
                            suffix.to_owned(),
                            None,
                        );
                    }
                }
            }
            LlmStreamDelta::AppendReasoning {
                text,
                block_index,
            } => {
                flush_pending_think_parse(acc, &mut ops);
                push_reasoning_delta(acc, &mut ops, text, block_index);
            }
            LlmStreamDelta::FinalizeReasoning {
                text,
                block_index,
            } => {
                if let Some(block_index) = block_index {
                    acc.finalized_reasoning_per_block
                        .insert(block_index, text.clone());
                } else {
                    acc.finalized_reasoning = Some(text.clone());
                }
                let replacement = if !acc.finalized_reasoning_per_block.is_empty() {
                    let mut blocks: Vec<_> = acc.finalized_reasoning_per_block.iter().collect();
                    blocks.sort_by_key(|(block_index, _)| **block_index);
                    blocks
                        .into_iter()
                        .map(|(_, text)| text.as_str())
                        .collect::<Vec<_>>()
                        .join("\n\n")
                } else {
                    text
                };
                ops.push(DeltaOp::SetReasoning {
                    text: replacement,
                });
            }
            LlmStreamDelta::AppendKeyedReasoning {
                text,
                reasoning_key,
            } => {
                flush_pending_think_parse(acc, &mut ops);
                push_keyed_reasoning_delta(acc, &mut ops, text, reasoning_key);
            }
            LlmStreamDelta::FinalizeKeyedReasoning {
                text,
                reasoning_key,
            } => {
                flush_pending_think_parse(acc, &mut ops);
                finalize_keyed_reasoning(acc, &mut ops, text, reasoning_key);
            }
            LlmStreamDelta::SetToolCalls {
                tool_calls,
            } => {
                let tool_calls = if !auth_token.is_empty() {
                    tool_calls
                        .into_iter()
                        .map(|mut tc| {
                            strip_mcp_prefix_from_tool_call(&mut tc);
                            tc
                        })
                        .collect()
                } else {
                    tool_calls
                };
                for tc in &tool_calls {
                    acc.tool_calls.merge(tc);
                }
                ops.push(DeltaOp::SetToolCalls {
                    tool_calls: acc.tool_calls.finalize(),
                });
            }
            LlmStreamDelta::FinalizeToolCalls {
                tool_calls,
            } => {
                let tool_calls = if !auth_token.is_empty() {
                    tool_calls
                        .into_iter()
                        .map(|mut tc| {
                            strip_mcp_prefix_from_tool_call(&mut tc);
                            tc
                        })
                        .collect()
                } else {
                    tool_calls
                };
                for tc in &tool_calls {
                    acc.tool_calls.set_final(tc);
                }
                ops.push(DeltaOp::SetToolCalls {
                    tool_calls: acc.tool_calls.finalize(),
                });
            }
            LlmStreamDelta::SetThinkingBlocks {
                blocks,
            } => {
                merge_thinking_blocks(&mut acc.thinking_blocks, blocks);
                ops.push(DeltaOp::SetThinkingBlocks {
                    blocks: acc.thinking_blocks.clone(),
                });
            }
            LlmStreamDelta::AddCitation {
                citation,
            } => {
                let dedupe =
                    citation.get("provider").and_then(Value::as_str) == Some("google_cloud_code");
                if !dedupe || !acc.citations.contains(&citation) {
                    acc.citations.push(citation.clone());
                    ops.push(DeltaOp::AddCitation {
                        citation,
                    });
                }
            }
            LlmStreamDelta::AddServerContentBlock {
                block,
            } => {
                let dedupe = block.get("type").and_then(Value::as_str)
                    == Some("google_cloud_code_inline_data");
                if !dedupe || !acc.server_content_blocks.contains(&block) {
                    acc.server_content_blocks.push(block.clone());
                    ops.push(DeltaOp::AddServerContentBlock {
                        block,
                    });
                }
            }
            LlmStreamDelta::SetUsage {
                usage,
            } => {
                acc.usage = Some(merge_usage(acc.usage.take(), usage.clone()));
                if let Some(ref merged) = acc.usage {
                    collector.on_usage(merged);
                    ops.push(DeltaOp::SetUsage {
                        usage: json!(merged),
                    });
                }
            }
            LlmStreamDelta::SetFinishReason {
                reason,
            } => {
                acc.finish_reason = Some(reason);
            }
            LlmStreamDelta::MergeExtra {
                extra,
            } => {
                for (k, v) in &extra {
                    match (acc.extra.get_mut(k), v) {
                        (Some(Value::Array(existing)), Value::Array(incoming)) => {
                            existing.extend(incoming.clone());
                        }
                        (Some(Value::Object(existing)), Value::Object(incoming)) => {
                            for (ik, iv) in incoming {
                                existing.insert(ik.clone(), iv.clone());
                            }
                        }
                        _ => {
                            acc.extra.insert(k.clone(), v.clone());
                        }
                    }
                }
                ops.push(DeltaOp::MergeExtra {
                    extra,
                });
            }
            LlmStreamDelta::Done => {
                stream_done = true;
                break;
            }
        }
    }

    if stream_done {
        flush_pending_function_calls_parse(acc, &mut ops);
    }

    if !ops.is_empty() {
        if has_visible_output(&ops) {
            collector.on_activity();
        }
        collector.on_delta_ops(0, ops);
    }

    Ok(stream_done)
}

#[cfg(test)]
pub(crate) fn process_activity_fixture<C: StreamCollector>(data: &str, collector: &mut C) {
    let mut accumulators = vec![ChoiceAccumulator::default()];
    process_stream_event_data(
        get_adapter(WireFormat::OpenaiResponses),
        "",
        data,
        &mut accumulators,
        collector,
        true,
    )
    .unwrap();
}

const MAX_NDJSON_LINE_BYTES: usize = 8 * 1024 * 1024;

fn invalid_ndjson_utf8(error: std::str::Utf8Error) -> StreamEventFailure {
    StreamEventFailure::Framing(format!("Malformed stream chunk: utf8: {error}"))
}

fn ndjson_line_size_error(size: usize) -> StreamEventFailure {
    StreamEventFailure::Framing(format!(
        "Ollama NDJSON line exceeds {MAX_NDJSON_LINE_BYTES} bytes ({size} bytes)"
    ))
}

fn process_ndjson_bytes<C: StreamCollector>(
    adapter: &dyn crate::llm::adapter::LlmWireAdapter,
    auth_token: &str,
    pending: &mut Vec<u8>,
    bytes: &[u8],
    accumulators: &mut [ChoiceAccumulator],
    collector: &mut C,
) -> Result<bool, StreamEventFailure> {
    for segment in bytes.split_inclusive(|b| *b == b'\n') {
        let segment_line_len = segment
            .iter()
            .position(|b| *b == b'\n')
            .unwrap_or(segment.len());
        let next_line_len = pending.len().saturating_add(segment_line_len);
        if next_line_len > MAX_NDJSON_LINE_BYTES {
            return Err(ndjson_line_size_error(next_line_len));
        }

        pending.extend_from_slice(segment);
        if process_complete_ndjson_lines(adapter, auth_token, pending, accumulators, collector)? {
            return Ok(true);
        }
        if pending.len() > MAX_NDJSON_LINE_BYTES {
            return Err(ndjson_line_size_error(pending.len()));
        }
    }
    Ok(false)
}

fn process_complete_ndjson_lines<C: StreamCollector>(
    adapter: &dyn crate::llm::adapter::LlmWireAdapter,
    auth_token: &str,
    pending: &mut Vec<u8>,
    accumulators: &mut [ChoiceAccumulator],
    collector: &mut C,
) -> Result<bool, StreamEventFailure> {
    loop {
        let Some(pos) = pending.iter().position(|b| *b == b'\n') else {
            if pending.len() > MAX_NDJSON_LINE_BYTES {
                return Err(ndjson_line_size_error(pending.len()));
            }
            return Ok(false);
        };
        let mut line: Vec<u8> = pending.drain(..=pos).collect();
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        if line.len() > MAX_NDJSON_LINE_BYTES {
            return Err(ndjson_line_size_error(line.len()));
        }
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        let data = std::str::from_utf8(&line).map_err(invalid_ndjson_utf8)?;
        if process_stream_event_data_classified(
            adapter,
            auth_token,
            data,
            accumulators,
            collector,
            true,
        )? {
            return Ok(true);
        }
    }
}

fn process_ndjson_eof<C: StreamCollector>(
    adapter: &dyn crate::llm::adapter::LlmWireAdapter,
    auth_token: &str,
    pending: &mut Vec<u8>,
    accumulators: &mut [ChoiceAccumulator],
    collector: &mut C,
) -> Result<bool, StreamEventFailure> {
    if pending.len() > MAX_NDJSON_LINE_BYTES {
        return Err(ndjson_line_size_error(pending.len()));
    }
    if pending.iter().all(|b| b.is_ascii_whitespace()) {
        pending.clear();
        return Ok(false);
    }
    let mut line = std::mem::take(pending);
    while line.last().is_some_and(|b| b.is_ascii_whitespace()) {
        line.pop();
    }
    if line.len() > MAX_NDJSON_LINE_BYTES {
        return Err(ndjson_line_size_error(line.len()));
    }
    let data = std::str::from_utf8(&line).map_err(invalid_ndjson_utf8)?;
    process_stream_event_data_classified(adapter, auth_token, data, accumulators, collector, true)
}

fn finalize_accumulators<C: StreamCollector>(
    mut accumulators: Vec<ChoiceAccumulator>,
    collector: &mut C,
) -> Vec<ChoiceFinal> {
    for (idx, acc) in accumulators.iter_mut().enumerate() {
        let mut tail_ops = Vec::new();
        flush_pending_function_calls_parse(acc, &mut tail_ops);
        flush_pending_think_parse(acc, &mut tail_ops);
        if !tail_ops.is_empty() {
            collector.on_delta_ops(idx, tail_ops);
        }
    }

    accumulators
        .into_iter()
        .enumerate()
        .map(|(idx, acc)| {
            collector.on_finish(idx, acc.finish_reason.clone());
            let keyed_reasoning = joined_keyed_reasoning(&acc);
            let reasoning = if !acc.reasoning_per_key.is_empty() {
                keyed_reasoning
            } else if !acc.finalized_reasoning_per_block.is_empty() {
                let mut blocks: Vec<_> = acc.finalized_reasoning_per_block.into_iter().collect();
                blocks.sort_by_key(|(block_index, _)| *block_index);
                blocks
                    .into_iter()
                    .map(|(_, text)| text)
                    .collect::<Vec<_>>()
                    .join("\n\n")
            } else {
                acc.finalized_reasoning.unwrap_or(acc.reasoning)
            };
            let thinking_blocks = if !acc.thinking_blocks.is_empty() && !reasoning.is_empty() {
                acc.thinking_blocks
                    .into_iter()
                    .map(|mut block| {
                        if let Some(obj) = block.as_object_mut() {
                            let is_anthropic_thinking =
                                obj.get("type").and_then(|t| t.as_str()) == Some("thinking");
                            let thinking_is_empty = obj
                                .get("thinking")
                                .and_then(|v| v.as_str())
                                .map_or(true, |s| s.trim().is_empty());
                            if is_anthropic_thinking && thinking_is_empty {
                                let block_idx = obj.get("index").and_then(|v| v.as_u64());
                                let reasoning_text = block_idx
                                    .and_then(|idx| acc.reasoning_per_block.get(&idx))
                                    .unwrap_or(&reasoning);
                                if !reasoning_text.is_empty() {
                                    obj.insert(
                                        "thinking".to_string(),
                                        json!(reasoning_text.clone()),
                                    );
                                }
                            }
                        }
                        block
                    })
                    .collect()
            } else if acc.thinking_blocks.is_empty() && !reasoning.is_empty() {
                vec![json!({
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": reasoning.clone()}]
                })]
            } else {
                acc.thinking_blocks
            };

            let raw_content = format!(
                "{}{}{}",
                acc.content, acc.function_calls_xml_raw, acc.pending_function_calls_parse
            );

            ChoiceFinal {
                content: acc.content,
                raw_content: raw_content,
                reasoning,
                thinking_blocks,
                tool_calls_raw: acc.tool_calls.finalize(),
                citations: acc.citations,
                server_content_blocks: acc.server_content_blocks,
                extra: {
                    let mut extra = acc.extra;
                    if !acc.content_per_block.is_empty() {
                        let mut text_blocks: Vec<_> = acc.content_per_block.into_iter().collect();
                        text_blocks.sort_by_key(|(idx, _)| *idx);
                        extra.insert(
                            "_anthropic_text_blocks".to_string(),
                            json!(text_blocks
                                .into_iter()
                                .map(|(idx, text)| { json!({"index": idx, "text": text}) })
                                .collect::<Vec<_>>()),
                        );
                    }
                    extra
                },
                finish_reason: acc.finish_reason,
                usage: acc.usage,
            }
        })
        .collect()
}

fn openai_codex_websocket_endpoint(model_rec: &BaseModelRecord) -> Option<&str> {
    if !is_openai_codex_chatgpt_backend(model_rec) {
        return None;
    }
    model_rec
        .extra_headers
        .get(crate::providers::openai_codex::CODEX_WEBSOCKET_ENDPOINT_HEADER)
        .map(String::as_str)
        .filter(|endpoint| !endpoint.trim().is_empty())
}

fn build_openai_codex_websocket_message(body: &Value) -> Value {
    let mut message = body.clone();
    if let Some(obj) = message.as_object_mut() {
        obj.insert("type".to_string(), json!("response.create"));
        obj.entry("client_metadata".to_string())
            .or_insert_with(|| json!({}));
        if let Some(meta) = obj
            .get_mut("client_metadata")
            .and_then(|v| v.as_object_mut())
        {
            meta.insert(
                "x-codex-ws-stream-request-start-ms".to_string(),
                json!(chrono::Utc::now().timestamp_millis().to_string()),
            );
        }
        message
    } else {
        json!({"type": "response.create", "request": body})
    }
}

fn websocket_header_entries(
    headers: &reqwest::header::HeaderMap,
    turn_state: Option<&str>,
) -> Result<Vec<(String, String)>, String> {
    let mut entries = Vec::new();
    for (key, value) in headers {
        let key = key.as_str().to_ascii_lowercase();
        if key == "accept"
            || key == "content-type"
            || key == "content-length"
            || key == "connection"
            || key == "host"
            || key.starts_with("sec-websocket-")
            || key.starts_with("x-refact-internal-")
        {
            continue;
        }
        let value = value
            .to_str()
            .map_err(|e| format!("WebSocket header '{}' is not valid UTF-8: {}", key, e))?;
        entries.push((key, value.to_string()));
    }
    entries.push((
        "openai-beta".to_string(),
        "responses_websockets=2026-02-06".to_string(),
    ));
    if let Some(turn_state) = turn_state.filter(|s| !s.trim().is_empty()) {
        entries.push(("x-codex-turn-state".to_string(), turn_state.to_string()));
    }
    Ok(entries)
}

#[derive(PartialEq, Eq)]
struct CodexWorkerKey {
    endpoint: String,
    model: String,
    headers: reqwest::header::HeaderMap,
    auth_scope: Option<(String, u64)>,
    incarnation: Option<refact_chat_api::versioned_settings::SettingsIncarnation>,
}

fn openai_codex_websocket_tls_connector() -> tokio_tungstenite::Connector {
    static CLIENT_CONFIG: std::sync::OnceLock<Arc<rustls::ClientConfig>> =
        std::sync::OnceLock::new();
    let client_config = CLIENT_CONFIG.get_or_init(|| {
        let root_certificates =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        Arc::new(
            rustls::ClientConfig::builder_with_provider(
                rustls::crypto::aws_lc_rs::default_provider().into(),
            )
            .with_safe_default_protocol_versions()
            .expect("aws-lc-rs supports the safe default protocol versions")
            .with_root_certificates(root_certificates)
            .with_no_client_auth(),
        )
    });
    tokio_tungstenite::Connector::Rustls(client_config.clone())
}

fn openai_codex_body_without_stateful_fields(body: &Value) -> Value {
    let mut cloned = body.clone();
    if let Some(obj) = cloned.as_object_mut() {
        obj.remove("input");
        obj.remove("previous_response_id");
        obj.remove("generate");
        obj.remove("client_metadata");
    }
    cloned
}

fn openai_codex_input_items(body: &Value) -> Option<&Vec<Value>> {
    body.get("input").and_then(|v| v.as_array())
}

fn openai_codex_delta_input(
    current_body: &Value,
    last_request_body: &Value,
    session: &CodexWebSocketConnection,
) -> Option<(String, Vec<Value>)> {
    let last_response = session.last_response.as_ref()?;
    if last_response.response_id.is_empty() {
        return None;
    }
    if openai_codex_body_without_stateful_fields(current_body)
        != openai_codex_body_without_stateful_fields(last_request_body)
    {
        return None;
    }

    let last_input = openai_codex_input_items(last_request_body)?;
    let current_input = openai_codex_input_items(current_body)?;
    let mut baseline = last_input.clone();
    baseline.extend(last_response.output_items.clone());
    if current_input.len() < baseline.len() {
        return None;
    }
    if !current_input
        .iter()
        .zip(baseline.iter())
        .all(|(a, b)| a == b)
    {
        return None;
    }

    Some((
        last_response.response_id.clone(),
        current_input[baseline.len()..].to_vec(),
    ))
}

fn prepare_openai_codex_websocket_body(body: &Value, session: &CodexWebSocketConnection) -> Value {
    let mut prepared = body.clone();
    if let (Some(obj), Some(last_request_body)) =
        (prepared.as_object_mut(), session.last_request_body.as_ref())
    {
        if let Some((previous_response_id, input_delta)) =
            openai_codex_delta_input(body, last_request_body, session)
        {
            obj.insert(
                "previous_response_id".to_string(),
                json!(previous_response_id),
            );
            obj.insert("input".to_string(), json!(input_delta));
        }
    }
    build_openai_codex_websocket_message(&prepared)
}

async fn openai_codex_worker_for_send(
    app: &AppState,
    chat_id: Option<&String>,
    owner: Option<Arc<tokio::sync::Mutex<ChatSession>>>,
    mut key: CodexWorkerKey,
    authority: &ProviderDispatchAuthority,
    goal_run: Option<&super::generation::GoalStreamExecution>,
) -> Result<
    (
        tokio::sync::mpsc::Sender<CodexWebSocketJob>,
        Option<CodexWebSocketWorker>,
    ),
    String,
> {
    let shutdown = app.gcx.http_listening.subscribe();
    let auth_watch = if let Some((provider_id, epoch)) = key.auth_scope.clone() {
        let watch = CodexAuthWatch {
            authority: authority.clone(),
            provider_id,
            epoch,
        };
        watch.ensure_current()?;
        Some(watch)
    } else {
        None
    };
    let session = match (owner, chat_id) {
        (Some(owner), _) => Some(owner),
        (None, Some(id)) => app.chat.sessions.committed_session(id),
        (None, None) => None,
    };
    if let Some(session) = session {
        let mut session = session.lock().await;
        if goal_run.is_some_and(|pin| !pin.matches(&session)) {
            return Err(GOAL_RUN_SEND_REFUSED.into());
        }
        key.incarnation = Some(session.settings_revision().incarnation());
        return session
            .openai_codex_websocket
            .worker_for(key, shutdown, auth_watch)
            .map(|tx| (tx, None));
    }
    let Some(chat_id) = chat_id else {
        let worker = CodexWebSocketWorker::start(key, shutdown, auth_watch)?;
        return Ok((worker.jobs.clone(), Some(worker)));
    };
    let mut sessions = OPENAI_CODEX_UNBOUND_WEBSOCKET_SESSIONS.lock().await;
    sessions.retain(|_, session| {
        session
            .worker
            .as_ref()
            .is_some_and(|worker| !worker.jobs.is_closed())
    });
    sessions
        .entry(chat_id.clone())
        .or_default()
        .worker_for(key, shutdown, auth_watch)
        .map(|tx| (tx, None))
}

impl OpenAICodexWebSocketSession {
    fn worker_for(
        &mut self,
        key: CodexWorkerKey,
        shutdown: tokio::sync::watch::Receiver<bool>,
        auth_watch: Option<CodexAuthWatch>,
    ) -> Result<tokio::sync::mpsc::Sender<CodexWebSocketJob>, String> {
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| worker.key == key && !worker.jobs.is_closed())
        {
            return Ok(self.worker.as_ref().unwrap().jobs.clone());
        }
        self.worker = None;
        let worker = CodexWebSocketWorker::start(key, shutdown, auth_watch)?;
        let jobs = worker.jobs.clone();
        self.worker = Some(worker);
        Ok(jobs)
    }
}

pub async fn clear_unbound_openai_codex_websocket_session(chat_id: &str) {
    OPENAI_CODEX_UNBOUND_WEBSOCKET_SESSIONS
        .lock()
        .await
        .remove(chat_id);
}

async fn commit_cache_guard_snapshot_if_needed(
    app: &AppState,
    model_id: &str,
    snapshot_for_commit: Option<(
        Arc<tokio::sync::Mutex<crate::chat::types::ChatSession>>,
        crate::chat::cache_guard::CacheGuardSnapshot,
    )>,
) {
    let Some((session_arc, snapshot)) = snapshot_for_commit else {
        return;
    };
    crate::chat::cache_guard::commit_cache_guard_snapshot(
        session_arc,
        snapshot,
        Some((app.clone(), model_id.to_owned())),
    )
    .await;
}

async fn ensure_openai_codex_websocket_connected(
    websocket_endpoint: &str,
    http_parts: &HttpParts,
    abort_flag: Option<Arc<AtomicBool>>,
    abort_token: Option<tokio_util::sync::CancellationToken>,
    connect_timeout: Duration,
    max_age: Duration,
    session: &mut CodexWebSocketConnection,
) -> Result<(), String> {
    if session.connection.is_some() {
        // A socket authenticated with a superseded bearer, or one too close to the
        // provider's connection lifetime, never carries a new request.
        let bearer = committed_request_bearer()?;
        let superseded = bearer.is_some() && session.bearer != bearer;
        let aged = session
            .opened_at
            .is_none_or(|opened| opened.elapsed() >= max_age);
        if !superseded && !aged {
            return Ok(());
        }
        detach_codex_connection(
            session,
            if superseded {
                "OAuth bearer rotated"
            } else {
                "connection lifetime"
            },
        );
    }

    let connect_started_at = Instant::now();
    let mut request = websocket_endpoint
        .into_client_request()
        .map_err(|e| format!("OpenAI Codex WebSocket request build failed: {}", e))?;
    {
        let headers = request.headers_mut();
        for (key, value) in
            websocket_header_entries(&http_parts.headers, session.turn_state.as_deref())?
        {
            let name = tokio_tungstenite::tungstenite::http::HeaderName::from_bytes(key.as_bytes())
                .map_err(|e| {
                    format!("OpenAI Codex WebSocket header '{}' is invalid: {}", key, e)
                })?;
            let value = tokio_tungstenite::tungstenite::http::HeaderValue::from_str(&value)
                .map_err(|e| {
                    format!(
                        "OpenAI Codex WebSocket header '{}' value is invalid: {}",
                        key, e
                    )
                })?;
            headers.insert(name, value);
        }
    }

    verify_provider_request().await?;
    if let Some(fence) = REQUEST_FENCE.try_with(Clone::clone).ok().flatten() {
        fence.verify_unsent_governance().await?;
    }
    verify_request_fence()?;
    if abort_requested(abort_flag.as_ref()) {
        return Err(ABORT_ERROR_MESSAGE.to_string());
    }
    // Sampled after the last await before the handshake: the socket opens with the newest
    // committed bearer, never an expired one.
    let bearer = committed_request_bearer()?;
    if let Some(bearer) = &bearer {
        let mut value = tokio_tungstenite::tungstenite::http::HeaderValue::from_str(&format!(
            "Bearer {bearer}"
        ))
        .map_err(|e| format!("Bearer credential cannot be used: {e}"))?;
        value.set_sensitive(true);
        request.headers_mut().insert(
            tokio_tungstenite::tungstenite::http::header::AUTHORIZATION,
            value,
        );
    }
    let connect = tokio::time::timeout(
        connect_timeout,
        connect_async_tls_with_config(
            request,
            None,
            false,
            Some(openai_codex_websocket_tls_connector()),
        ),
    );
    let (websocket, response) = tokio::select! {
        result = connect => result
            .map_err(|_| "OpenAI Codex WebSocket connect timed out".to_string())?
            .map_err(|e| match e {
                tokio_tungstenite::tungstenite::Error::Io(_) => format!("OpenAI Codex WebSocket connection setup I/O failed: {e}"),
                tokio_tungstenite::tungstenite::Error::Http(response) => format!("LLM error ({}): OpenAI Codex WebSocket handshake rejected", response.status()),
                _ => format!("OpenAI Codex WebSocket connect failed: {e}"),
            })?,
        _ = wait_for_abort_signal(abort_token.clone()) => return Err(ABORT_ERROR_MESSAGE.to_string()),
    };
    if let Some(turn_state) = response
        .headers()
        .get("x-codex-turn-state")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
    {
        session.turn_state = Some(turn_state.to_string());
    }
    session.connection = Some(websocket);
    session.bearer = bearer;
    session.opened_at = Some(connect_started_at);
    tracing::info!(
        elapsed_ms = connect_started_at.elapsed().as_millis() as u64,
        has_turn_state = session.turn_state.is_some(),
        "OpenAI Codex WebSocket connected"
    );
    Ok(())
}

struct StreamDeadlines {
    settings: tokio::sync::watch::Receiver<(Duration, Duration)>,
    started: tokio::time::Instant,
    last_activity: tokio::time::Instant,
    total: std::pin::Pin<Box<tokio::time::Sleep>>,
    idle: std::pin::Pin<Box<tokio::time::Sleep>>,
}

impl StreamDeadlines {
    fn new(settings: tokio::sync::watch::Receiver<(Duration, Duration)>) -> Self {
        let started = tokio::time::Instant::now();
        let (total, idle) = *settings.borrow();
        Self {
            settings,
            started,
            last_activity: started,
            total: Box::pin(tokio::time::sleep_until(started + total)),
            idle: Box::pin(tokio::time::sleep_until(started + idle)),
        }
    }

    fn progress(&mut self) {
        self.last_activity = tokio::time::Instant::now();
        self.idle
            .as_mut()
            .reset(self.last_activity + self.settings.borrow().1);
    }

    async fn expired(&mut self) -> bool {
        loop {
            tokio::select! {
                biased;
                result = self.settings.changed() => {
                    if result.is_err() {
                        return tokio::select! { _ = &mut self.total => true, _ = &mut self.idle => false };
                    }
                    let (total, idle) = *self.settings.borrow_and_update();
                    self.total.as_mut().reset(self.started + total);
                    self.idle.as_mut().reset(self.last_activity + idle);
                }
                _ = &mut self.total => return true,
                _ = &mut self.idle => return false,
            }
        }
    }
}

async fn run_openai_codex_websocket_exchange(
    websocket_endpoint: &str,
    http_parts: &HttpParts,
    auth_token: &str,
    abort_flag: Option<Arc<AtomicBool>>,
    abort_token: Option<tokio_util::sync::CancellationToken>,
    connect_timeout: Duration,
    max_age: Duration,
    session: &mut CodexWebSocketConnection,
    progress: Option<&StreamProgress>,
    collector: &mut CodexWebSocketCollector,
    auth_watch: Option<&CodexAuthWatch>,
) -> Result<Vec<ChoiceFinal>, String> {
    let mut reopened = false;
    let (message, incremental, previous_response_id) = loop {
        ensure_openai_codex_websocket_connected(
            websocket_endpoint,
            http_parts,
            abort_flag.clone(),
            abort_token.clone(),
            connect_timeout,
            max_age,
            session,
        )
        .await?;
        let request_body = prepare_openai_codex_websocket_body(&http_parts.body, session);
        let previous_response_id = request_body
            .get("previous_response_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let incremental = request_body.get("previous_response_id").is_some();
        let message =
            tokio_tungstenite::tungstenite::Message::Text(request_body.to_string().into());
        if let Some(watch) = auth_watch {
            watch.ensure_current()?;
        }
        match admit_model_send_bound(
            progress,
            abort_flag.as_ref(),
            session.bearer.as_deref(),
            None,
        )
        .await
        {
            // A rotation replaced the bearer this socket opened with while nothing was
            // sent on it: reopen once with the newest bearer, never more.
            Err(error) if error == BEARER_SUPERSEDED && !reopened => {
                reopened = true;
                detach_codex_connection(session, "OAuth bearer rotated");
            }
            admitted => {
                admitted?;
                break (message, incremental, previous_response_id);
            }
        }
    };
    let websocket = session
        .connection
        .as_mut()
        .ok_or("OpenAI Codex WebSocket connection is unavailable")?;
    if let Some(progress) = progress {
        progress.mark_timing(super::request_timing::Stage::ProviderSend);
    }
    let send = websocket.send(message);
    tokio::select! {
        result = send => result.map_err(|e| after_prompt_handoff(format!("OpenAI Codex WebSocket send failed: {e}")))?,
        _ = wait_for_abort_signal(abort_token.clone()) => return Err(ABORT_ERROR_MESSAGE.to_string()),
    };

    let mut accumulators: Vec<ChoiceAccumulator> = vec![ChoiceAccumulator::default()];
    let mut response_tracker = OpenAICodexWebSocketResponseTracker::default();
    let mut stream_done = false;
    // Whether the provider answered this frame with a response event. From then on the
    // prompt may have been taken, so every failure of this frame leaves delivery unknown
    // and none is replayed. The worker runs one frame at a time on its socket and drops
    // the socket on any frame between requests, so every event read here answers ours.
    let mut response_started = false;
    let mut deadlines = StreamDeadlines::new(crate::runtime_settings::subscribe_stream_timeouts());
    let aborted = wait_for_abort_signal(abort_token);
    tokio::pin!(aborted);

    loop {
        if stream_done {
            break;
        }
        let message = tokio::select! {
            biased;
            _ = &mut aborted => return Err(ABORT_ERROR_MESSAGE.to_owned()),
            total = deadlines.expired() => return Err(codex_frame_lost(
                response_started,
                if total { "OpenAI Codex WebSocket stream timeout" } else { "OpenAI Codex WebSocket stream stalled" },
            )),
            maybe_message = websocket.next() => {
                match maybe_message {
                    Some(Ok(message)) => message,
                    Some(Err(e)) => {
                        return Err(codex_frame_lost(response_started, format!("OpenAI Codex WebSocket stream error: {e}")));
                    }
                    None => {
                        if !stream_done {
                            return Err(codex_frame_lost(response_started, "OpenAI Codex WebSocket ended before completion"));
                        }
                        break;
                    }
                }
            }
        };

        let data = match message {
            tokio_tungstenite::tungstenite::Message::Text(text) => text.to_string(),
            tokio_tungstenite::tungstenite::Message::Binary(bytes) => {
                String::from_utf8(bytes.to_vec()).map_err(|e| {
                    codex_frame_lost(
                        response_started,
                        format!("OpenAI Codex WebSocket binary message was not UTF-8: {}", e),
                    )
                })?
            }
            tokio_tungstenite::tungstenite::Message::Ping(_)
            | tokio_tungstenite::tungstenite::Message::Pong(_) => continue,
            tokio_tungstenite::tungstenite::Message::Close(_) => {
                if stream_done {
                    break;
                }
                return Err(codex_frame_lost(
                    response_started,
                    "OpenAI Codex WebSocket closed before completion",
                ));
            }
            tokio_tungstenite::tungstenite::Message::Frame(_) => continue,
        };

        if let Some(progress) = progress {
            progress.mark_timing(super::request_timing::Stage::FirstWireByte);
        }
        let event: Value = serde_json::from_str(&data).map_err(|error| {
            codex_frame_lost(response_started, format!("Malformed stream chunk: {error}"))
        })?;
        if let Some(error) = openai_codex_websocket_error_message(&event) {
            if response_started {
                // The provider took the frame: no error, not even a missing previous
                // response, proves the prompt was not processed.
                tracing::warn!(%error, "OpenAI Codex WebSocket request failed after the provider accepted it");
                return Err(DELIVERY_UNKNOWN.into());
            }
            if codex_websocket_error_is_foreign(&event, previous_response_id.as_deref()) {
                tracing::warn!(%error, "OpenAI Codex WebSocket error names another request");
                return Err(DELIVERY_UNKNOWN.into());
            }
            if codex_websocket_connection_limit(&event) {
                // The frame was written and nothing ties the error to it, so delivery is
                // unknown whatever status the error carries: never replay. Retire the
                // socket so the next turn opens a new one.
                detach_codex_connection(session, "connection lifetime reached");
                tracing::warn!(%error, "OpenAI Codex WebSocket connection limit reached after the prompt was sent");
                return Err(DELIVERY_UNKNOWN.into());
            }
            if incremental && !collector.delta_enqueued && codex_websocket_missing_response(&event)
            {
                session.last_request_body = None;
                session.last_response = None;
                return Err(format!(
                    "OpenAI Codex WebSocket incremental request rejected: {error}"
                ));
            }
            // The provider's refusal of this frame: classified as it reads.
            return Err(error);
        }
        response_started |= event
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| kind.starts_with("response."));
        response_tracker.observe_event(&event);
        match crate::llm::adapters::openai_responses::OpenAiResponsesAdapter::parse_stream_event(
            &event,
        ) {
            Ok(deltas) => {
                stream_done =
                    apply_stream_event_deltas(deltas, auth_token, &mut accumulators, collector)?;
                if std::mem::take(&mut collector.made_progress) {
                    deadlines.progress();
                }
            }
            Err(StreamParseError::Skip) => {}
            Err(StreamParseError::FatalError(error)) => {
                return Err(codex_frame_lost(
                    response_started,
                    format!("LLM error: {error}"),
                ))
            }
            Err(StreamParseError::MalformedChunk(error)) => {
                return Err(codex_frame_lost(
                    response_started,
                    format!("Malformed stream chunk: {error}"),
                ))
            }
        }
        collector.flush().await?;
    }

    session.last_request_body = Some(http_parts.body.clone());
    session.last_response = response_tracker.into_last_response();
    let results = finalize_accumulators(accumulators, collector);
    collector.flush().await?;
    Ok(results)
}

async fn close_openai_codex_websocket_connection(
    mut websocket: super::openai_codex_ws::CodexWebSocket,
    reason: &str,
) {
    #[cfg(test)]
    if let Ok((entered, release)) = CODEX_WS_CLOSE_BARRIER.try_with(Clone::clone) {
        entered.notify_one();
        let _ = tokio::time::timeout(Duration::from_secs(10), release.notified()).await;
    }
    match tokio::time::timeout(Duration::from_millis(500), websocket.close(None)).await {
        Ok(Ok(())) => {
            tracing::debug!(reason, "OpenAI Codex WebSocket connection closed");
        }
        Ok(Err(error)) => {
            tracing::debug!(reason, %error, "OpenAI Codex WebSocket close failed");
        }
        Err(_) => {
            tracing::debug!(reason, "OpenAI Codex WebSocket close timed out");
        }
    }
}

const CODEX_WS_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const CODEX_WS_EVENT_CAPACITY: usize = 32;
/// The provider ends a Responses WebSocket connection 60 minutes after it opens. A
/// request never starts on a connection older than this, leaving room for its response.
const CODEX_WS_MAX_AGE: Duration = Duration::from_secs(45 * 60);
/// The provider refused a request because its connection reached the lifetime limit.
fn codex_websocket_connection_limit(event: &Value) -> bool {
    [event.get("code"), event.pointer("/error/code")]
        .into_iter()
        .flatten()
        .any(|code| code.as_str() == Some("websocket_connection_limit_reached"))
}

tokio::task_local! {
    #[cfg(test)]
    static CODEX_WS_IDLE_OVERRIDE: Duration;
    #[cfg(test)]
    static CODEX_WS_MAX_AGE_OVERRIDE: Duration;
    #[cfg(test)]
    static CODEX_WS_CLOSE_BARRIER: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
}

#[derive(Default)]
struct CodexWebSocketCollector {
    pending: Vec<CollectorReplayEvent>,
    activity: Option<Arc<tokio::sync::Notify>>,
    events: Option<tokio::sync::mpsc::Sender<CollectorReplayEvent>>,
    delta_enqueued: bool,
    made_progress: bool,
}

impl CodexWebSocketCollector {
    async fn flush(&mut self) -> Result<(), String> {
        let sender = self.events.as_ref().expect("worker event channel");
        for event in self.pending.drain(..) {
            sender
                .send(event)
                .await
                .map_err(|_| ABORT_ERROR_MESSAGE.to_owned())?;
        }
        Ok(())
    }
}

impl StreamCollector for CodexWebSocketCollector {
    fn on_activity(&mut self) {
        if let Some(activity) = self.activity.as_ref() {
            activity.notify_one();
        }
    }

    fn on_delta_ops(&mut self, choice_idx: usize, ops: Vec<DeltaOp>) {
        self.delta_enqueued |= has_visible_output(&ops);
        self.made_progress |= qualifies_idle_progress(&ops);
        self.pending
            .push(CollectorReplayEvent::DeltaOps(choice_idx, ops));
    }

    fn on_usage(&mut self, usage: &ChatUsage) {
        self.pending
            .push(CollectorReplayEvent::Usage(usage.clone()));
    }

    fn on_finish(&mut self, choice_idx: usize, finish_reason: Option<String>) {
        self.pending
            .push(CollectorReplayEvent::Finish(choice_idx, finish_reason));
    }
}

struct CodexWebSocketJob {
    websocket_endpoint: String,
    http_parts: HttpParts,
    auth_token: String,
    abort_flag: Option<Arc<AtomicBool>>,
    abort_token: Option<tokio_util::sync::CancellationToken>,
    connect_timeout: Duration,
    /// The oldest connection a request may start on.
    max_age: Duration,
    recovery_budget: Option<Arc<refact_core::recovery::RecoveryBudget>>,
    progress: Option<StreamProgress>,
    provider_scope: Option<super::handlers::instant_settings::ProviderScope>,
    reconstruction_delivery_fenced: bool,
    collector: CodexWebSocketCollector,
    fence: Option<RequestFence>,
    count_handoff: Option<CountHandoff>,
    auth_retry: bool,
    result: tokio::sync::oneshot::Sender<Result<Vec<ChoiceFinal>, String>>,
}

#[derive(Clone)]
struct CodexAuthWatch {
    authority: ProviderDispatchAuthority,
    provider_id: String,
    epoch: u64,
}

impl CodexAuthWatch {
    fn ensure_current(&self) -> Result<(), String> {
        if self.authority.is_closed() {
            return Err("Provider registry closed".into());
        }
        if self
            .authority
            .snapshot()
            .instance(&self.provider_id)
            .auth_epoch
            != Some(self.epoch)
        {
            return Err("Codex OAuth credentials changed before dispatch".into());
        }
        Ok(())
    }
}

async fn wait_for_codex_auth_revocation(watch: Option<CodexAuthWatch>) {
    let Some(mut watch) = watch else {
        return std::future::pending().await;
    };
    while watch.ensure_current().is_ok() && watch.authority.changed().await {}
}

pub(crate) struct CodexWebSocketWorker {
    key: CodexWorkerKey,
    jobs: tokio::sync::mpsc::Sender<CodexWebSocketJob>,
    stop: tokio_util::sync::CancellationToken,
    owner_runtime: tokio::runtime::Handle,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl CodexWebSocketWorker {
    fn start(
        key: CodexWorkerKey,
        shutdown: tokio::sync::watch::Receiver<bool>,
        auth_watch: Option<CodexAuthWatch>,
    ) -> Result<Self, String> {
        let (jobs, receiver) = tokio::sync::mpsc::channel(1);
        let stop = tokio_util::sync::CancellationToken::new();
        let worker_stop = stop.clone();
        let owner_runtime = tokio::runtime::Handle::current();
        let idle_timeout = CODEX_WS_IDLE_TIMEOUT;
        #[cfg(test)]
        let idle_timeout = CODEX_WS_IDLE_OVERRIDE
            .try_with(|value| *value)
            .unwrap_or(idle_timeout);
        #[cfg(test)]
        let close_barrier = CODEX_WS_CLOSE_BARRIER.try_with(Clone::clone).ok();
        let thread = std::thread::Builder::new()
            .name("openai-codex-websocket".to_owned())
            .stack_size(openai_codex_websocket_thread_stack_bytes())
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                let worker = codex_websocket_worker_loop(
                    receiver,
                    worker_stop,
                    shutdown,
                    idle_timeout,
                    auth_watch,
                );
                #[cfg(test)]
                if let Some(barrier) = close_barrier {
                    runtime.block_on(CODEX_WS_CLOSE_BARRIER.scope(barrier, worker));
                    return;
                }
                runtime.block_on(worker);
            })
            .map_err(|error| format!("OpenAI Codex WebSocket worker start failed: {error}"))?;
        Ok(Self {
            key,
            jobs,
            stop,
            owner_runtime,
            thread: Some(thread),
        })
    }
}

impl Drop for CodexWebSocketWorker {
    fn drop(&mut self) {
        self.stop.cancel();
        if let Some(thread) = self.thread.take() {
            self.owner_runtime.spawn_blocking(move || {
                if thread.join().is_err() {
                    tracing::warn!("OpenAI Codex WebSocket worker panicked");
                }
            });
        }
    }
}

async fn close_codex_worker_connection(session: &mut CodexWebSocketConnection, reason: &str) {
    if let Some(websocket) = session.reset() {
        close_openai_codex_websocket_connection(websocket, reason).await;
    }
}

/// Replaces the connection without waiting for its close: a send never waits on the
/// socket it is leaving. The worker waits for tracked closes before it exits.
fn detach_codex_connection(session: &mut CodexWebSocketConnection, reason: &'static str) {
    if let Some(websocket) = session.reset() {
        session
            .closing
            .spawn(close_openai_codex_websocket_connection(websocket, reason));
    }
}

async fn codex_websocket_worker_loop(
    mut jobs: tokio::sync::mpsc::Receiver<CodexWebSocketJob>,
    stop: tokio_util::sync::CancellationToken,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    idle_timeout: Duration,
    auth_watch: Option<CodexAuthWatch>,
) {
    use tokio_tungstenite::tungstenite::Message;
    let mut session = CodexWebSocketConnection::default();
    let shutdown = async {
        if !*shutdown.borrow_and_update() {
            let _ = shutdown.wait_for(|active| *active).await;
        }
        let _ = shutdown.wait_for(|active| !*active).await;
    };
    tokio::pin!(shutdown);
    let auth_revoked = wait_for_codex_auth_revocation(auth_watch.clone());
    tokio::pin!(auth_revoked);
    let idle = tokio::time::sleep(idle_timeout);
    tokio::pin!(idle);
    loop {
        let job = tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            _ = &mut shutdown => break,
            _ = &mut auth_revoked => break,
            frame = async { session.connection.as_mut().expect("connected").next().await }, if session.connection.is_some() => {
                match frame {
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {
                        let socket = session.connection.as_mut().unwrap();
                        if !matches!(tokio::time::timeout(Duration::from_millis(500), socket.flush()).await, Ok(Ok(()))) {
                            close_codex_worker_connection(&mut session, "idle heartbeat failed").await;
                        }
                    }
                    _ => close_codex_worker_connection(&mut session, "idle peer closed or sent unexpected data").await,
                }
                continue;
            }
            job = jobs.recv() => match job { Some(job) => job, None => break },
            _ = &mut idle => break,
        };
        let CodexWebSocketJob {
            websocket_endpoint,
            http_parts,
            auth_token,
            abort_flag,
            abort_token,
            connect_timeout,
            max_age,
            recovery_budget,
            progress,
            provider_scope,
            reconstruction_delivery_fenced,
            mut collector,
            mut result,
            fence,
            count_handoff,
            auth_retry,
        } = job;
        let outcome = {
            let exchange = async {
                reserve_model_send(recovery_budget.as_ref())?;
                for attempt in 0..2 {
                    let request = run_openai_codex_websocket_exchange(
                        &websocket_endpoint,
                        &http_parts,
                        &auth_token,
                        abort_flag.clone(),
                        abort_token.clone(),
                        connect_timeout,
                        max_age,
                        &mut session,
                        progress.as_ref(),
                        &mut collector,
                        auth_watch.as_ref(),
                    );
                    let outcome = if attempt == 0 {
                        request.await
                    } else {
                        AUTH_RETRY.scope((), request).await
                    };
                    match outcome {
                        Err(error)
                            if attempt == 0
                                && error.starts_with(
                                    "OpenAI Codex WebSocket incremental request rejected:",
                                ) =>
                        {
                            invalidate_count_handoff();
                            if let Some(budget) = recovery_budget.as_ref() {
                                budget.start_recovery();
                            }
                            reserve_model_send(recovery_budget.as_ref())?;
                        }
                        Err(error)
                            if attempt == 0
                                && error.starts_with(
                                    "OpenAI Codex WebSocket connection setup I/O failed:",
                                ) => {}
                        other => return other,
                    }
                }
                unreachable!()
            };
            let exchange = with_provider_scope(
                provider_scope,
                COUNT_HANDOFF.scope(
                    count_handoff,
                    REQUEST_FENCE.scope(fence, async {
                        if auth_retry {
                            AUTH_RETRY.scope((), exchange).await
                        } else {
                            exchange.await
                        }
                    }),
                ),
            );
            let exchange = async {
                if reconstruction_delivery_fenced {
                    RECONSTRUCTION_DELIVERY_FENCE.scope((), exchange).await
                } else {
                    exchange.await
                }
            };
            tokio::select! {
                biased;
                _ = stop.cancelled() => Err(ABORT_ERROR_MESSAGE.to_owned()),
                _ = &mut shutdown => Err(ABORT_ERROR_MESSAGE.to_owned()),
                _ = result.closed() => Err(ABORT_ERROR_MESSAGE.to_owned()),
                _ = wait_for_abort_signal(abort_token.clone()) => Err(ABORT_ERROR_MESSAGE.to_owned()),
                error = wait_for_recovery_stop(recovery_budget.clone()) => Err(error),
                outcome = exchange => outcome,
            }
        };
        drop(collector);
        let failed = outcome.is_err();
        let delivered = result.send(outcome).is_ok();
        if failed || !delivered {
            close_codex_worker_connection(&mut session, "interrupted").await;
        }
        idle.as_mut()
            .reset(tokio::time::Instant::now() + idle_timeout);
    }
    jobs.close();
    close_codex_worker_connection(&mut session, "worker shutdown").await;
    session.closing.close();
    session.closing.wait().await;
}

fn copy_http_parts(parts: &HttpParts) -> HttpParts {
    HttpParts {
        url: parts.url.clone(),
        headers: parts.headers.clone(),
        body: parts.body.clone(),
    }
}

fn set_oauth_retry_headers(
    headers: &mut reqwest::header::HeaderMap,
    model: &BaseModelRecord,
) -> Result<(), String> {
    let bearer = if model.auth_token.is_empty() {
        &model.api_key
    } else {
        &model.auth_token
    };
    set_bearer_authorization_header(headers, bearer)
}

async fn refresh_oauth_after_rejection(
    app: &AppState,
    params: &StreamRunParams,
    status: reqwest::StatusCode,
) -> Result<Option<crate::providers::oauth_refresh::RefreshReceipt>, String> {
    #[cfg(test)]
    if let Some(id) = claude_code_instance_id(&params.model_rec) {
        if let Ok(provider) = claude_cloud_tests::REFRESH_HOOK.try_with(|hook| {
            let mut hook = hook.borrow_mut();
            let config = params
                .model_rec
                .extra_headers
                .get(refact_core::claude_backend::CLAUDE_TRANSPORT_HEADER)
                .and_then(|value| {
                    serde_json::from_str::<refact_core::claude_backend::ClaudeTransportConfig>(
                        value,
                    )
                    .ok()
                });
            let token = config
                .and_then(|config| config.auth_token)
                .unwrap_or_else(|| params.model_rec.auth_token.clone());
            hook.calls.push((id.to_owned(), status, token));
            hook.provider.clone()
        }) {
            let Some(provider) = provider else {
                return Ok(None);
            };
            let mut model = params.model_rec.clone();
            if model
                .extra_headers
                .contains_key(refact_core::claude_backend::CLAUDE_TRANSPORT_HEADER)
            {
                if !provider.is_console_oauth() {
                    return Err("Claude OAuth mode changed during refresh".into());
                }
                model.extra_headers.insert(
                    refact_core::claude_backend::CLAUDE_TRANSPORT_HEADER.into(),
                    serde_json::to_string(&provider.resolved_transport()).unwrap(),
                );
            } else {
                if !provider.is_subscription() {
                    return Err("Claude OAuth mode changed during refresh".into());
                }
                model.auth_token = provider.resolve_auth()?;
            }
            return Ok(Some(
                crate::providers::oauth_refresh::RefreshReceipt::fixture(&app.gcx, model).await,
            ));
        }
    }
    if crate::providers::oauth_refresh::model_oauth_auth_epoch(&params.model_rec).is_none() {
        return Ok(None);
    }
    verify_provider_retry().await?;
    tokio::select! {
        biased;
        _ = wait_for_abort_signal(params.abort_token.clone()) => Err(ABORT_ERROR_MESSAGE.to_owned()),
        receipt = crate::providers::oauth_refresh::refresh_pinned_oauth_model_for_retry(&app.gcx, &params.model_rec, status) => receipt,
    }
}

async fn run_codex_websocket_job<C: StreamCollector>(
    app: &AppState,
    params: &StreamRunParams,
    websocket_endpoint: &str,
    mut http_parts: HttpParts,
    connect_timeout: Duration,
    progress: Option<&StreamProgress>,
    collector: &mut C,
    partial_output_emitted: &mut bool,
) -> Result<Vec<ChoiceFinal>, String> {
    let mut fence = match REQUEST_FENCE.try_with(Clone::clone).ok().flatten() {
        Some(fence) if fence.matches_goal_run(params) => fence,
        Some(_) => return Err(GOAL_RUN_SEND_REFUSED.into()),
        None if params.goal_run.is_some() => return Err(GOAL_RUN_SEND_REFUSED.into()),
        None => {
            let model_id = params.model_rec.id.as_str();
            let provider_instance = model_id.split('/').next().unwrap_or_default();
            let authority = app.gcx.provider_dispatch_authority.clone();
            let (provider_revision, pin) = {
                let snapshot = authority.snapshot();
                let pin = published_provider()
                    .filter(|provider| provider.is_model(model_id))
                    .unwrap_or_else(|| PublishedProvider::current(&snapshot, &params.model_rec));
                (snapshot.instance(provider_instance).caps_revision, pin)
            };
            RequestFence {
                app: app.clone(),
                authority,
                provider_instance: provider_instance.to_owned(),
                provider_revision,
                published_provider: Some(pin),
                reconstruction_selected: reconstruction_dispatch()
                    .map(|dispatch| dispatch.selected),
                oauth_epoch: crate::providers::oauth_refresh::model_oauth_auth_epoch(
                    &params.model_rec,
                ),
                oauth: None,
                filename: None,
                isolated_secondary: false,
                history_session: None,
                runner_history: None,
                sent_history: None,
                goal_run: None,
                governance: None,
            }
        }
    };
    let auth_scope = openai_codex_instance_id(&params.model_rec).and_then(|id| {
        crate::providers::oauth_refresh::model_oauth_auth_epoch(&params.model_rec)
            .map(|epoch| (id.to_owned(), epoch))
    });
    // Key the socket to the newest committed credential of the same account.
    let rotated = {
        let snapshot = fence.authority.snapshot();
        if let Some((provider_id, epoch)) = &auth_scope {
            if snapshot.instance(provider_id).auth_epoch != Some(*epoch) {
                return Err("Codex OAuth credentials changed before dispatch".into());
            }
        }
        fence.verify_snapshot(&snapshot)?;
        fence.rotated_bearer(&snapshot, None, None)?
    };
    if let Some(bearer) = rotated {
        set_bearer_authorization_header(&mut http_parts.headers, &bearer)?;
        if let Some(binding) = &mut fence.oauth {
            binding.bearer = bearer;
        }
    }
    let key = CodexWorkerKey {
        endpoint: websocket_endpoint.to_owned(),
        model: params.model_rec.id.clone(),
        headers: http_parts.headers.clone(),
        auth_scope,
        incarnation: None,
    };
    let owner = if let Some(pin) = &fence.goal_run {
        Some(pin.execution.owner.upgrade().ok_or(GOAL_RUN_SEND_REFUSED)?)
    } else {
        fence
            .runner_history
            .as_ref()
            .map(|runner| runner.session.upgrade().ok_or(ABORT_ERROR_MESSAGE))
            .transpose()?
    };
    let chat_id = params
        .chat_id
        .as_ref()
        .filter(|_| !fence.isolated_secondary);
    let (jobs, _ephemeral_owner) = openai_codex_worker_for_send(
        app,
        chat_id,
        owner,
        key,
        &fence.authority,
        fence.goal_run.as_deref(),
    )
    .await?;
    let (result, outcome) = tokio::sync::oneshot::channel();
    let (events, events_rx) = tokio::sync::mpsc::channel(CODEX_WS_EVENT_CAPACITY);
    let activity = Arc::new(tokio::sync::Notify::new());
    let job = CodexWebSocketJob {
        websocket_endpoint: websocket_endpoint.to_owned(),
        http_parts,
        auth_token: params.model_rec.auth_token.clone(),
        abort_flag: params.abort_flag.clone(),
        abort_token: params.abort_token.clone(),
        connect_timeout,
        max_age: {
            #[cfg(test)]
            let max_age = CODEX_WS_MAX_AGE_OVERRIDE
                .try_with(|value| *value)
                .unwrap_or(CODEX_WS_MAX_AGE);
            #[cfg(not(test))]
            let max_age = CODEX_WS_MAX_AGE;
            max_age
        },
        recovery_budget: params.recovery_budget.clone(),
        progress: progress.cloned(),
        provider_scope: capture_provider_scope(),
        reconstruction_delivery_fenced: reconstruction_delivery_fenced(),
        collector: CodexWebSocketCollector {
            events: Some(events),
            activity: Some(activity.clone()),
            ..Default::default()
        },
        result,
        fence: Some(fence),
        count_handoff: COUNT_HANDOFF.try_with(Clone::clone).ok().flatten(),
        auth_retry: AUTH_RETRY.try_with(|_| ()).is_ok(),
    };
    tokio::select! {
        biased;
        _ = wait_for_abort_signal(params.abort_token.clone()) => return Err(ABORT_ERROR_MESSAGE.to_owned()),
        error = wait_for_recovery_stop(params.recovery_budget.clone()) => return Err(error),
        sent = jobs.send(job) => sent.map_err(|_| "OpenAI Codex WebSocket worker stopped".to_owned())?,
    }
    receive_codex_worker_events(
        params,
        outcome,
        events_rx,
        &activity,
        collector,
        partial_output_emitted,
    )
    .await
}

async fn receive_codex_worker_events<C: StreamCollector>(
    params: &StreamRunParams,
    mut outcome: tokio::sync::oneshot::Receiver<Result<Vec<ChoiceFinal>, String>>,
    mut events_rx: tokio::sync::mpsc::Receiver<CollectorReplayEvent>,
    activity: &tokio::sync::Notify,
    collector: &mut C,
    partial_output_emitted: &mut bool,
) -> Result<Vec<ChoiceFinal>, String> {
    let mut events_open = true;
    let result = loop {
        tokio::select! {
            result = &mut outcome => break result.map_err(|_| "OpenAI Codex WebSocket worker stopped without a result".to_owned())?,
            _ = wait_for_abort_signal(params.abort_token.clone()) => break Err(ABORT_ERROR_MESSAGE.to_owned()),
            error = wait_for_recovery_stop(params.recovery_budget.clone()) => break Err(error),
            event = events_rx.recv(), if events_open => {
                if let Some(event) = event {
                    *partial_output_emitted |= event.apply(collector);
                } else {
                    events_open = false;
                }
            }
            _ = activity.notified() => {
                if !abort_requested(params.abort_flag.as_ref()) {
                    collector.on_activity();
                }
            }
        }
    };
    if result.is_ok()
        && !abort_requested(params.abort_flag.as_ref())
        && activity.notified().now_or_never().is_some()
    {
        collector.on_activity();
    }
    let mut tail = 0;
    while let Ok(event) = events_rx.try_recv() {
        *partial_output_emitted |= event.apply(collector);
        tail += 1;
        if tail % 16 == 0 {
            tokio::task::yield_now().await;
        }
    }
    result
}

fn stream_error_has_rate_limit_status(event: &Value) -> bool {
    fn is_rate_limit_value(value: &Value) -> bool {
        value.as_u64() == Some(429)
            || value.as_str().is_some_and(|status| {
                matches!(
                    status,
                    "429"
                        | "rate_limit_error"
                        | "rate_limit_exceeded"
                        | "too_many_requests"
                        | "RESOURCE_EXHAUSTED"
                )
            })
    }
    [
        Some(event),
        event.get("error"),
        event.pointer("/response/error"),
    ]
    .into_iter()
    .flatten()
    .any(|error| {
        ["status", "status_code", "code", "type"]
            .iter()
            .any(|field| error.get(*field).is_some_and(is_rate_limit_value))
    })
}

fn openai_codex_websocket_error_message(event: &Value) -> Option<String> {
    if event.get("type").and_then(|t| t.as_str()) != Some("error") {
        return None;
    }
    let status = event
        .get("status")
        .or_else(|| event.get("status_code"))
        .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()));
    let nested = event.get("error");
    let code = nested
        .and_then(|e| e.get("code"))
        .or_else(|| event.get("code"))
        .and_then(|v| v.as_str());
    let message = nested
        .and_then(|e| e.get("message"))
        .or_else(|| event.get("message"))
        .and_then(|v| v.as_str())
        .unwrap_or("websocket error");
    if stream_error_has_rate_limit_status(event) {
        return Some(format!(
            "LLM error (429 Too Many Requests): OpenAI Codex WebSocket status=429: {message}"
        ));
    }
    Some(match (status, code) {
        (Some(status), Some(code)) => {
            format!("OpenAI Codex WebSocket error status={status} code={code}: {message}")
        }
        (Some(status), None) => {
            format!("OpenAI Codex WebSocket error status={status}: {message}")
        }
        (None, Some(code)) => format!("OpenAI Codex WebSocket error code={code}: {message}"),
        (None, None) => format!("OpenAI Codex WebSocket error: {message}"),
    })
}

/// Whether a Codex WebSocket error event names another request. Before any response event
/// the frame has no response id, and its frames carry no request or event id, so any such
/// id belongs to another request; a previous response id must be the one the frame
/// continued from. A server's own event id is not checked.
fn codex_websocket_error_is_foreign(event: &Value, previous_response_id: Option<&str>) -> bool {
    [Some(event), event.get("error")]
        .into_iter()
        .flatten()
        .any(|location| {
            [
                "response_id",
                "request_id",
                "client_request_id",
                "client_event_id",
            ]
            .into_iter()
            .any(|name| location.get(name).is_some_and(|id| !id.is_null()))
                || location
                    .pointer("/response/id")
                    .is_some_and(|id| !id.is_null())
                || location.get("previous_response_id").is_some_and(|id| {
                    !id.is_null()
                        && id
                            .as_str()
                            .is_none_or(|id| id.is_empty() || Some(id) != previous_response_id)
                })
        })
        || event
            .pointer("/error/event_id")
            .is_some_and(|id| !id.is_null())
}

fn codex_websocket_missing_response(event: &Value) -> bool {
    !stream_error_has_rate_limit_status(event)
        && event
            .pointer("/error/code")
            .or_else(|| event.get("code"))
            .and_then(Value::as_str)
            == Some("previous_response_not_found")
}

fn response_stream_with_timing(
    response: reqwest::Response,
) -> impl futures::Stream<Item = Result<hyper::body::Bytes, reqwest::Error>> + Send {
    let mut timing = super::request_timing::capture();
    response.bytes_stream().map(move |chunk| {
        if chunk.as_ref().is_ok_and(|bytes| !bytes.is_empty()) {
            if let Some(timing) = timing.take() {
                timing.mark(super::request_timing::Stage::FirstWireByte);
            }
        }
        chunk
    })
}

async fn run_llm_ndjson_request<C: StreamCollector>(
    response: reqwest::Response,
    adapter: &dyn crate::llm::adapter::LlmWireAdapter,
    auth_token: &str,
    abort_flag: Option<Arc<AtomicBool>>,
    abort_token: Option<tokio_util::sync::CancellationToken>,
    collector: &mut C,
    request_sent_at: Option<Instant>,
    chat_id: Option<&str>,
    bedrock: bool,
    delivery_fenced: bool,
) -> Result<Vec<ChoiceFinal>, String> {
    consume_llm_ndjson_frames(
        response_stream_with_timing(response),
        adapter,
        auth_token,
        abort_flag,
        abort_token,
        collector,
        request_sent_at,
        chat_id,
        bedrock,
        delivery_fenced,
        crate::runtime_settings::subscribe_stream_timeouts(),
    )
    .await
}

async fn consume_llm_ndjson_frames<C: StreamCollector>(
    stream: impl futures::Stream<Item = Result<hyper::body::Bytes, reqwest::Error>> + Send,
    adapter: &dyn crate::llm::adapter::LlmWireAdapter,
    auth_token: &str,
    abort_flag: Option<Arc<AtomicBool>>,
    abort_token: Option<tokio_util::sync::CancellationToken>,
    collector: &mut C,
    request_sent_at: Option<Instant>,
    chat_id: Option<&str>,
    bedrock: bool,
    delivery_fenced: bool,
    timeouts: tokio::sync::watch::Receiver<(Duration, Duration)>,
) -> Result<Vec<ChoiceFinal>, String> {
    if abort_requested(abort_flag.as_ref()) {
        return Err(ABORT_ERROR_MESSAGE.to_string());
    }
    tokio::pin!(stream);
    let mut pending = Vec::new();
    let mut decoder = refact_claude_cloud::BedrockEventStreamDecoder::new();
    let mut accumulators: Vec<ChoiceAccumulator> = vec![ChoiceAccumulator::default()];
    let mut stream_done = false;
    let mut provider_ttft_recorded = false;
    let mut deadlines = StreamDeadlines::new(timeouts);
    let aborted = wait_for_abort_signal(abort_token);
    tokio::pin!(aborted);

    let bedrock_error = |error: refact_claude_cloud::BedrockStreamError, ambiguous| match error {
        refact_claude_cloud::BedrockStreamError::Framing(message) => {
            lost_prompt_response(ambiguous, message)
        }
        refact_claude_cloud::BedrockStreamError::Rejection(message) => message,
    };
    let mut partial_output_emitted = false;
    let mut tracked = PartialOutputCollector {
        collector,
        partial_output_emitted: &mut partial_output_emitted,
        made_progress: false,
    };

    loop {
        if stream_done {
            break;
        }
        // After visible output the partial flag blocks replay; retain the transport cause.
        let delivery_ambiguous = delivery_fenced && !*tracked.partial_output_emitted;
        let bytes = tokio::select! {
            biased;
            _ = &mut aborted => return Err(ABORT_ERROR_MESSAGE.to_owned()),
            total = deadlines.expired() => return Err(lost_prompt_response(
                delivery_ambiguous, if total { "LLM stream timeout" } else { "LLM stream stalled" },
            )),
            maybe_bytes = stream.next() => {
                match maybe_bytes {
                    Some(Ok(bytes)) => bytes,
                    Some(Err(e)) => {
                        return Err(lost_prompt_response(
                            delivery_ambiguous,
                            safe_provider_error_diagnostic(&format!("Stream error: {}", e.without_url())),
                        ));
                    }
                    None => {
                        if bedrock {
                            decoder.finish_checked().map_err(|e| bedrock_error(e, delivery_ambiguous))?;
                        } else if process_ndjson_eof(
                            adapter,
                            auth_token,
                            &mut pending,
                            &mut accumulators,
                            &mut tracked,
                        ).map_err(|e| e.native_message(delivery_fenced && !*tracked.partial_output_emitted))? {
                            break;
                        }
                        // A final NDJSON record without a newline can emit the first delta here.
                        return Err(lost_prompt_response(
                            delivery_fenced && !*tracked.partial_output_emitted,
                            INCOMPLETE_STREAM,
                        ));
                    }
                }
            }
        };
        let mut has_complete_event = request_sent_at.is_some() && !provider_ttft_recorded && {
            let mut line_has_content = false;
            pending.iter().chain(bytes.iter()).any(|byte| {
                if *byte == b'\n' {
                    let complete = line_has_content;
                    line_has_content = false;
                    complete
                } else {
                    line_has_content |= !byte.is_ascii_whitespace();
                    false
                }
            })
        };
        stream_done = if bedrock {
            let mut done = false;
            let events = decoder
                .push_checked(&bytes)
                .map_err(|e| bedrock_error(e, delivery_ambiguous))?;
            has_complete_event = !events.is_empty();
            for data in events {
                done |= process_stream_event_data_classified(
                    adapter,
                    auth_token,
                    &data,
                    &mut accumulators,
                    &mut tracked,
                    true,
                )
                .map_err(|e| {
                    e.native_message(delivery_fenced && !*tracked.partial_output_emitted)
                })?;
            }
            if delivery_fenced {
                decoder.check_failure_kind().map_err(|e| {
                    bedrock_error(e, delivery_fenced && !*tracked.partial_output_emitted)
                })?;
            }
            done
        } else {
            process_ndjson_bytes(
                adapter,
                auth_token,
                &mut pending,
                &bytes,
                &mut accumulators,
                &mut tracked,
            )
            .map_err(|e| e.native_message(delivery_fenced && !*tracked.partial_output_emitted))?
        };
        if std::mem::take(&mut tracked.made_progress) {
            deadlines.progress();
        }
        if !provider_ttft_recorded && has_complete_event {
            if let Some(started_at) = request_sent_at {
                perf_diagnostics::record(
                    PerfComponent::StreamProviderTtft,
                    chat_id,
                    PerfOutcome::Success,
                    started_at
                        .elapsed()
                        .as_micros()
                        .try_into()
                        .unwrap_or(u64::MAX),
                    None,
                    None,
                    None,
                );
            }
            provider_ttft_recorded = true;
        }
    }

    if bedrock {
        decoder
            .finish_checked()
            .map_err(|e| bedrock_error(e, delivery_fenced && !*tracked.partial_output_emitted))?;
    }
    Ok(finalize_accumulators(accumulators, collector))
}

#[derive(Clone)]
pub(super) struct StreamProgress {
    session: Weak<tokio::sync::Mutex<ChatSession>>,
    turn_id: u32,
    message_id: String,
    timing: Option<Arc<super::request_timing::RequestTiming>>,
}

impl StreamProgress {
    pub(super) fn new(
        session: &Arc<tokio::sync::Mutex<ChatSession>>,
        turn_id: u32,
        message_id: String,
    ) -> Self {
        Self {
            session: Arc::downgrade(session),
            turn_id,
            message_id,
            timing: super::request_timing::capture(),
        }
    }

    pub(super) fn mark_timing(&self, stage: super::request_timing::Stage) {
        if let Some(timing) = &self.timing {
            timing.mark(stage);
        }
    }

    pub(super) fn message_id(&self) -> &str {
        &self.message_id
    }

    pub(super) fn advance_locked(&self, session: &mut ChatSession, stage: TurnProgressStage) {
        if !session.abort_flag.load(Ordering::Acquire)
            && !session.user_interrupt_flag.load(Ordering::Acquire)
            && session
                .draft_message
                .as_ref()
                .is_some_and(|draft| draft.message_id == self.message_id)
            && session
                .recovery_budget
                .as_ref()
                .is_none_or(|budget| budget.check().is_ok())
        {
            session.advance_turn_progress(self.turn_id, stage);
        }
    }
}

async fn advance_stream_progress(progress: Option<&StreamProgress>, stage: TurnProgressStage) {
    if let Some(progress) = progress {
        if let Some(session) = progress.session.upgrade() {
            progress.advance_locked(&mut *session.lock().await, stage);
        }
    }
}

pub enum LlmStreamOutcome {
    Choices(Vec<ChoiceFinal>),
    PausedForCacheGuard,
}

pub(crate) const PROVIDER_CHANGED: &str =
    "Provider configuration changed before dispatch. Wait for capabilities to refresh, then retry the reply.";
const MODEL_GONE: &str =
    "The selected model is no longer available from its provider. Choose another model to retry.";
/// A connection authenticated with a bearer that a same-account rotation replaced.
const BEARER_SUPERSEDED: &str =
    "Provider OAuth credentials rotated before dispatch on an authenticated connection. Retry the reply.";

/// What a pin compares with the committed provider state.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PinnedAuthority {
    /// The model's own dispatch authority.
    Model(refact_providers::ModelAuthority),
    /// The instance caps revision of a record whose authority is not known yet.
    Revision(Option<u64>),
    /// The publication the request was prepared from does not provide the model.
    Missing,
}

/// The selected model's dispatch authority: its provider-wide settings, with the account
/// they belong to but without rotating OAuth secrets, its own selection and configuration
/// entries, and whether its provider's own selection enables it. Edits elsewhere on the
/// provider, including other models' selection, leave it unchanged; disabling or
/// reconfiguring this model, removing its provider, or any transport, credential or
/// account change changes it.
#[derive(Clone, Debug)]
pub(super) struct PublishedProvider {
    /// The chat model id.
    model_id: String,
    instance: String,
    /// The id the provider lists and selects the model by.
    model: String,
    authority: PinnedAuthority,
    /// The auth epoch of the account a confirmed draft was resolved under. A model's
    /// authority leaves the account's rotating secrets out, so an account switch with the
    /// same identity fields keeps it; this refuses that switch. Unpinned without a draft.
    account: Option<u64>,
    refusal: &'static str,
}

impl PublishedProvider {
    /// `provider_model` is the id the provider lists and selects the model by, see
    /// [`crate::caps::provider_model_id`].
    fn new(model_id: &str, provider_model: &str, authority: PinnedAuthority) -> Self {
        let instance = model_id
            .split_once('/')
            .map_or(model_id, |(instance, _)| instance);
        Self {
            model_id: model_id.to_owned(),
            instance: instance.to_owned(),
            model: provider_model.to_owned(),
            authority,
            account: None,
            refusal: PROVIDER_CHANGED,
        }
    }

    /// Pins the account a confirmed draft was resolved under.
    pub(super) fn with_account(mut self, auth_epoch: Option<u64>) -> Self {
        self.account = auth_epoch;
        self
    }

    /// The account this pin holds a confirmed draft to, if any.
    pub(super) fn account(&self) -> Option<u64> {
        self.account
    }

    /// Whether the registry is open and its provider still on the pinned account; any
    /// account passes for a pin without one.
    pub(super) fn account_current(&self, authority: &ProviderDispatchAuthority) -> bool {
        let snapshot = authority.snapshot();
        !authority.is_closed() && self.account_matches(snapshot.instance(&self.instance).auth_epoch)
    }

    fn account_matches(&self, auth_epoch: Option<u64>) -> bool {
        self.account
            .is_none_or(|account| auth_epoch == Some(account))
    }

    /// Pins a model to the authority its published caps were projected from. A model the
    /// publication does not provide is refused; one whose provider has no dispatch
    /// authority keeps the instance caps revision it was published with.
    pub(super) fn published(
        model_id: &str,
        published: &crate::global_context::PublishedChatCaps,
    ) -> Self {
        let record = published.caps.chat_models.get(model_id);
        let provider_model = record.map_or_else(
            || model_id.split_once('/').map_or("", |(_, model)| model),
            |record| crate::caps::provider_model_id(&record.base),
        );
        let authority = match published.model_authority(model_id) {
            Some(authority) => PinnedAuthority::Model(authority),
            None if record.is_some() => {
                let instance = model_id
                    .split_once('/')
                    .map_or(model_id, |(instance, _)| instance);
                PinnedAuthority::Revision(published.provider_revisions.get(instance).copied())
            }
            None => PinnedAuthority::Missing,
        };
        Self::new(model_id, provider_model, authority)
    }

    /// Pins a record prepared without an inherited pin. A record carries the authority it
    /// was published with, so a selection edit refuses it even without a caps revision
    /// change, while a later listing that omits the model withdraws nothing. A record
    /// without one adopts what the current publication of its caps revision gives its
    /// model, or else keeps its revision until [`Self::establish`].
    pub(super) fn for_record(
        record: &BaseModelRecord,
        published: Option<&crate::global_context::PublishedChatCaps>,
    ) -> Option<Self> {
        let (instance, _) = record.id.split_once('/')?;
        let provider_model = crate::caps::provider_model_id(record);
        if let Some(digest) = record.provider_model_authority {
            let authority = refact_providers::ModelAuthority::from_digest(digest);
            return Some(Self::new(
                &record.id,
                provider_model,
                PinnedAuthority::Model(authority),
            ));
        }
        let revision = record.provider_caps_revision?;
        // Two listed ids can project to one chat id, so the publication's record has to be
        // this very model before its pin is adopted.
        Some(
            match published.filter(|published| {
                published.provider_revisions.get(instance) == Some(&revision)
                    && published
                        .caps
                        .chat_models
                        .get(&record.id)
                        .is_some_and(|listed| {
                            crate::caps::provider_model_id(&listed.base) == provider_model
                        })
            }) {
                Some(published) => Self::published(&record.id, published),
                None => Self::new(
                    &record.id,
                    provider_model,
                    PinnedAuthority::Revision(Some(revision)),
                ),
            },
        )
    }

    /// A pin for advisory checks of a model record: the authority it carries, or its
    /// caps revision.
    pub(super) fn from_model(model: &BaseModelRecord) -> Option<Self> {
        let authority = match model.provider_model_authority {
            Some(digest) => {
                PinnedAuthority::Model(refact_providers::ModelAuthority::from_digest(digest))
            }
            None => PinnedAuthority::Revision(Some(model.provider_caps_revision?)),
        };
        Some(Self::new(
            &model.id,
            crate::caps::provider_model_id(model),
            authority,
        ))
    }

    /// The committed authority of a request prepared without a published pin. A provider
    /// without dispatch authority keeps its instance caps revision.
    fn current(snapshot: &ProviderDispatchSnapshot, model: &BaseModelRecord) -> Self {
        let instance = model
            .id
            .split_once('/')
            .map_or(model.id.as_str(), |(instance, _)| instance);
        let provider_model = crate::caps::provider_model_id(model);
        let authority = match snapshot.model_authority(instance, provider_model) {
            Some(authority) => PinnedAuthority::Model(authority),
            None => PinnedAuthority::Revision(snapshot.instance(instance).caps_revision),
        };
        Self {
            refusal: super::handlers::instant_settings::SETTINGS_DISPATCH_REFUSED,
            ..Self::new(&model.id, provider_model, authority)
        }
    }

    /// The model's own dispatch authority, when the pin has one.
    pub(super) fn model_authority(&self) -> Option<refact_providers::ModelAuthority> {
        match self.authority {
            PinnedAuthority::Model(authority) => Some(authority),
            PinnedAuthority::Revision(_) | PinnedAuthority::Missing => None,
        }
    }

    pub(super) fn is_model(&self, model_id: &str) -> bool {
        self.model_id == model_id
    }

    pub(super) fn verify(&self, registry: &ProviderRegistry) -> Result<(), String> {
        self.verify_current(
            registry.instance_caps_revision(&self.instance),
            registry.auth_epoch(&self.instance),
            || registry.model_authority(&self.instance, &self.model),
        )
    }

    pub(super) fn matches(&self, snapshot: &ProviderDispatchSnapshot) -> bool {
        self.verify_snapshot(snapshot).is_ok()
    }

    pub(super) fn verify_published(
        &self,
        authority: &ProviderDispatchAuthority,
    ) -> Result<(), String> {
        let snapshot = authority.snapshot();
        if authority.is_closed() {
            return Err("Provider registry closed".into());
        }
        self.verify_snapshot(&snapshot)
    }

    /// Verifies a lagging record. A revision cannot see selection edits, and a provider's
    /// selection never admits a model on its own, so a record its provider can authorize
    /// is refused here and re-resolved from the committed provider instead
    /// ([`committed_chat_model`]); only a provider without dispatch authority keeps the
    /// revision pin.
    pub(super) fn establish(
        &mut self,
        authority: &ProviderDispatchAuthority,
    ) -> Result<(), String> {
        let snapshot = authority.snapshot();
        if authority.is_closed() {
            return Err("Provider registry closed".into());
        }
        self.verify_snapshot(&snapshot)?;
        if matches!(self.authority, PinnedAuthority::Revision(_))
            && snapshot
                .model_authority(&self.instance, &self.model)
                .is_some()
        {
            return Err(MODEL_GONE.into());
        }
        Ok(())
    }

    fn verify_snapshot(&self, snapshot: &ProviderDispatchSnapshot) -> Result<(), String> {
        let current = snapshot.instance(&self.instance);
        self.verify_current(current.caps_revision, current.auth_epoch, || {
            snapshot.model_authority(&self.instance, &self.model)
        })
    }

    fn verify_current(
        &self,
        revision: Option<u64>,
        auth_epoch: Option<u64>,
        authority: impl FnOnce() -> Option<refact_providers::ModelAuthority>,
    ) -> Result<(), String> {
        let unchanged = match self.authority {
            PinnedAuthority::Model(pinned) => authority() == Some(pinned),
            PinnedAuthority::Revision(pinned) => revision == pinned,
            PinnedAuthority::Missing => return Err(MODEL_GONE.into()),
        };
        if !unchanged || !self.account_matches(auth_epoch) {
            return Err(self.refusal.into());
        }
        Ok(())
    }
}

/// Whether a published model can still dispatch: its own authority is unchanged, or the
/// committed provider still provides it. Never waits and never reads configuration.
pub fn committed_model_available(
    gcx: &crate::global_context::GlobalContext,
    published: &crate::global_context::PublishedChatCaps,
    model: &BaseModelRecord,
) -> bool {
    !gcx.provider_dispatch_authority.is_closed()
        && (PublishedProvider::published(&model.id, published)
            .verify_published(&gcx.provider_dispatch_authority)
            .is_ok()
            || committed_chat_model(gcx, model, published).is_ok())
}

/// Re-resolves a model whose published record lags a provider edit, from the committed
/// provider alone and without reading configuration: its own listing, or discovery
/// metadata whose account and model authority are unchanged. The provider's selection
/// may refuse the model but never admits one these do not provide. The record is built
/// and stamped under one committed provider state; nothing published is restamped.
pub(super) fn committed_chat_model(
    gcx: &crate::global_context::GlobalContext,
    model: &BaseModelRecord,
    published: &crate::global_context::PublishedChatCaps,
) -> Result<(Arc<crate::caps::ChatModelRecord>, PublishedProvider), String> {
    let gone = || MODEL_GONE.to_owned();
    let model_id = model.id.as_str();
    let (instance, _) = model_id.split_once('/').ok_or_else(gone)?;
    let provider_model = crate::caps::provider_model_id(model);
    let authority = &gcx.provider_dispatch_authority;
    let (provider, pin, revision, epoch) = {
        let snapshot = authority.snapshot();
        if authority.is_closed() {
            return Err(gone());
        }
        let provider = snapshot.provider(instance).ok_or_else(gone)?;
        let pin = PublishedProvider {
            refusal: PROVIDER_CHANGED,
            ..PublishedProvider::current(&snapshot, model)
        };
        let current = snapshot.instance(instance);
        let epoch = current
            .auth_epoch
            .filter(|_| crate::global_context::is_oauth_base(provider.base_provider_name()));
        (provider, pin, current.caps_revision, epoch)
    };
    if !provider.model_selected(provider_model) {
        return Err(gone());
    }
    // A discovery-only model is rebuilt from its discovered metadata under the committed
    // provider while its own authority, and the account discovery ran under, are unchanged.
    let discovered = published
        .caps
        .discovered_models
        .get(instance)
        .filter(|discovered| discovered.auth_epoch == epoch)
        .filter(|discovered| {
            pin.model_authority().is_some_and(|authority| {
                discovered.model_authorities.get(provider_model) == Some(&authority.digest())
            })
        })
        .and_then(|discovered| {
            discovered
                .models
                .iter()
                .find(|candidate| candidate.enabled && candidate.id == provider_model)
        });
    let mut record = crate::caps::project_committed_model(
        provider.as_ref(),
        epoch,
        &published.caps.model_caps,
        model_id,
        provider_model,
        discovered,
    )
    .ok_or_else(gone)?;
    // Another listed id can project to the same chat id. Only this model's own listing is
    // projected, so a selected sibling never displaces it; the check stays as a defense.
    if crate::caps::provider_model_id(&record.base) != provider_model {
        return Err(gone());
    }
    let stamped = Arc::make_mut(&mut record);
    stamped.base.provider_caps_revision = revision;
    stamped.base.provider_model_authority =
        pin.model_authority().map(|authority| authority.digest());
    Ok((record, pin))
}

tokio::task_local! {
    static PUBLISHED_PROVIDER: Option<PublishedProvider>;
}

pub(super) fn published_provider() -> Option<PublishedProvider> {
    PUBLISHED_PROVIDER.try_with(Clone::clone).ok().flatten()
}

pub(super) async fn with_published_provider<F: std::future::Future>(
    provider: Option<PublishedProvider>,
    future: F,
) -> F::Output {
    PUBLISHED_PROVIDER.scope(provider, future).await
}

// Overflow recovery may run more than one analysis candidate. It may not adopt a newer
// publication, change the selected turn's authority, or recapture mutable prompt governance.
#[derive(Clone)]
pub(crate) struct ReconstructionDispatch {
    pub(super) selected: PublishedProvider,
    pub(super) publication: Arc<crate::global_context::PublishedChatCaps>,
    pub(crate) governance: Option<GovernedRequest>,
}

impl std::fmt::Debug for ReconstructionDispatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReconstructionDispatch")
            .field("selected", &self.selected)
            .finish_non_exhaustive()
    }
}

impl ReconstructionDispatch {
    pub(crate) fn verify(&self, authority: &ProviderDispatchAuthority) -> Result<(), String> {
        self.selected.verify_published(authority)
    }

    pub(crate) async fn with_candidate<F: std::future::Future>(
        &self,
        gcx: &crate::global_context::GlobalContext,
        model: &BaseModelRecord,
        future: F,
    ) -> Result<F::Output, String> {
        self.verify(&gcx.provider_dispatch_authority)?;
        let pin = if self.selected.is_model(&model.id) {
            self.selected.clone()
        } else {
            let record = self
                .publication
                .caps
                .chat_models
                .get(&model.id)
                .ok_or_else(|| PROVIDER_CHANGED.to_owned())?;
            PublishedProvider::published(&model.id, &self.publication).with_account(
                crate::providers::oauth_refresh::model_oauth_auth_epoch(&record.base),
            )
        };
        if pin.model != crate::caps::provider_model_id(model) {
            return Err(PROVIDER_CHANGED.into());
        }
        pin.verify_published(&gcx.provider_dispatch_authority)?;
        Ok(with_published_provider(Some(pin), future).await)
    }
}

tokio::task_local! {
    pub(crate) static RECONSTRUCTION_DISPATCH: Option<ReconstructionDispatch>;
}

pub(crate) fn reconstruction_dispatch() -> Option<ReconstructionDispatch> {
    RECONSTRUCTION_DISPATCH
        .try_with(Clone::clone)
        .ok()
        .flatten()
}

pub(crate) fn terminal_reconstruction_refusal(message: &str) -> bool {
    reconstruction_dispatch().is_some()
        && matches!(
            message,
            PROVIDER_CHANGED
                | MODEL_GONE
                | super::handlers::instant_settings::SETTINGS_DISPATCH_REFUSED
                | "Provider registry closed"
        )
}

/// The selected model's pin decides provider authority. Without a model pin,
/// `provider_revision` fences structural edits to the provider.
#[derive(Clone)]
struct RequestFence {
    app: AppState,
    authority: ProviderDispatchAuthority,
    provider_instance: String,
    provider_revision: Option<u64>,
    published_provider: Option<PublishedProvider>,
    reconstruction_selected: Option<PublishedProvider>,
    oauth_epoch: Option<u64>,
    oauth: Option<OAuthBinding>,
    filename: Option<Arc<FilenameDispatch>>,
    isolated_secondary: bool,
    history_session: Option<Weak<tokio::sync::Mutex<ChatSession>>>,
    runner_history: Option<RunnerHistory>,
    sent_history: Option<Arc<super::cache_diagnostics::PreparedSentHistory>>,
    goal_run: Option<Arc<super::generation::GoalStreamExecution>>,
    governance: Option<GovernedRequest>,
}

/// A prompt owner can differ from the private checkpoint owner of an in-memory runner.
#[derive(Clone)]
pub(crate) struct GovernedRequest {
    pub(crate) pin: ProviderGovernance,
    pub(crate) owner: Weak<tokio::sync::Mutex<ChatSession>>,
}

/// Explicit owner for a continuing runner request. Standalone requests never acquire one.
#[derive(Clone)]
pub(crate) struct RunnerHistory {
    pub session: Weak<tokio::sync::Mutex<ChatSession>>,
    pub lease: Option<String>,
    pub reset_generation: u64,
    pub terminal_without_tools: bool,
    pub attachment: Option<Arc<refact_chat_api::ThreadParams>>,
}

struct FilenameDispatch {
    paths: Vec<std::path::PathBuf>,
    mcp_skill_servers: std::collections::BTreeSet<String>,
    model: String,
}

/// The OAuth bearer a prepared request carries and the model it was resolved for.
#[derive(Clone)]
struct OAuthBinding {
    model: Arc<BaseModelRecord>,
    bearer: String,
}

impl OAuthBinding {
    fn from_receipt(receipt: &crate::providers::oauth_refresh::RefreshReceipt) -> Self {
        Self {
            model: Arc::new(receipt.model.clone()),
            bearer: receipt.bearer().to_owned(),
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct CountHandoff(Arc<std::sync::Mutex<Option<RequestFence>>>);

impl CountHandoff {
    pub(super) async fn scope<F: std::future::Future>(&self, future: F) -> F::Output {
        COUNT_HANDOFF.scope(Some(self.clone()), future).await
    }

    pub(super) fn is_current(&self) -> bool {
        self.0.lock().unwrap().is_some()
    }

    pub(super) fn verify(&self, registry: &ProviderRegistry) -> Result<(), LlmStreamError> {
        let handoff = self.0.lock().unwrap();
        let fence = handoff
            .as_ref()
            .ok_or_else(|| ABORT_ERROR_MESSAGE.to_owned())?;
        fence.verify_locked(registry)?;
        fence.verify_filename()?;
        Ok(())
    }
}

tokio::task_local! {
    static REQUEST_FENCE: Option<RequestFence>;
    static AUTH_RETRY: ();
    static OAUTH_DISPATCH: Option<(u64, OAuthBinding)>;
    static COUNT_HANDOFF: Option<CountHandoff>;
}

impl RequestFence {
    fn matches_goal_run(&self, params: &StreamRunParams) -> bool {
        match (&self.goal_run, &params.goal_run) {
            (None, None) => true,
            (Some(prepared), Some(current)) => {
                Arc::ptr_eq(prepared, current)
                    && params
                        .chat_id
                        .as_deref()
                        .is_some_and(|chat| current.execution.authority.controls_chat(chat))
            }
            _ => false,
        }
    }

    fn verify(&self) -> Result<(), String> {
        self.verify_snapshot(&self.authority.snapshot())
    }

    fn verify_snapshot(&self, snapshot: &ProviderDispatchSnapshot) -> Result<(), String> {
        if self.authority.is_closed() {
            return Err("Provider registry closed".into());
        }
        if let Some(selected) = &self.reconstruction_selected {
            selected.verify_snapshot(snapshot)?;
        }
        let current = snapshot.instance(&self.provider_instance);
        match &self.published_provider {
            Some(provider) => provider.verify_snapshot(snapshot)?,
            None => self.verify_revision(current.caps_revision)?,
        }
        self.verify_auth_epoch(current.auth_epoch)
    }

    fn verify_locked(&self, providers: &ProviderRegistry) -> Result<(), String> {
        if let Some(selected) = &self.reconstruction_selected {
            selected.verify(providers)?;
        }
        match &self.published_provider {
            Some(provider) => provider.verify(providers)?,
            None => {
                self.verify_revision(providers.instance_caps_revision(&self.provider_instance))?
            }
        }
        self.verify_auth_epoch(providers.auth_epoch(&self.provider_instance))
    }

    fn verify_revision(&self, revision: Option<u64>) -> Result<(), String> {
        if revision != self.provider_revision {
            return Err(super::handlers::instant_settings::SETTINGS_DISPATCH_REFUSED.into());
        }
        Ok(())
    }

    fn verify_auth_epoch(&self, auth_epoch: Option<u64>) -> Result<(), String> {
        if self
            .oauth_epoch
            .is_some_and(|epoch| auth_epoch != Some(epoch))
        {
            return Err("Provider OAuth credentials changed before dispatch".into());
        }
        Ok(())
    }

    fn rebind_oauth(&mut self, receipt: &crate::providers::oauth_refresh::RefreshReceipt) {
        self.provider_revision = Some(receipt.structural_revision());
        self.oauth_epoch = Some(receipt.auth_epoch);
        self.oauth = Some(OAuthBinding::from_receipt(receipt));
    }

    /// The newest committed OAuth bearer, never an expired one.
    fn committed_bearer(
        &self,
        snapshot: &ProviderDispatchSnapshot,
    ) -> Result<Option<String>, String> {
        let Some(binding) = &self.oauth else {
            return Ok(None);
        };
        let changed = || "Provider OAuth credentials changed before dispatch".to_owned();
        let (bearer, expires_at) =
            crate::providers::oauth_refresh::committed_oauth_bearer(snapshot, &binding.model)?
                .ok_or_else(changed)?;
        if bearer.is_empty() || expires_at <= chrono::Utc::now().timestamp_millis() {
            return Err(format!(
                "OAuth credentials for provider '{}' changed or are unavailable",
                self.provider_instance
            ));
        }
        bearer_header(&bearer)?;
        Ok(Some(bearer))
    }

    /// The newest committed bearer when a same-identity rotation replaced the one the
    /// request carries. A request sent on `fixed` credentials cannot take a replacement,
    /// so a rotation refuses it instead.
    fn rotated_bearer(
        &self,
        snapshot: &ProviderDispatchSnapshot,
        fixed: Option<&str>,
        sent: Option<&str>,
    ) -> Result<Option<String>, String> {
        let Some(bearer) = self.committed_bearer(snapshot)? else {
            return Ok(None);
        };
        // Compared with the bearer the request carries now, which an earlier admission may
        // have rebound, not with the one it was prepared with.
        let sent = fixed
            .or(sent)
            .or(self.oauth.as_ref().map(|binding| binding.bearer.as_str()));
        if sent == Some(bearer.as_str()) {
            return Ok(None);
        }
        if fixed.is_some() {
            return Err(BEARER_SUPERSEDED.into());
        }
        Ok(Some(bearer))
    }
}

/// The newest committed bearer the current request must carry, verified with its pin.
fn committed_request_bearer() -> Result<Option<String>, String> {
    REQUEST_FENCE
        .try_with(|fence| match fence {
            Some(fence) => {
                let snapshot = fence.authority.snapshot();
                fence.verify_snapshot(&snapshot)?;
                fence.committed_bearer(&snapshot)
            }
            None => Ok(None),
        })
        .unwrap_or(Ok(None))
}

fn bearer_header(token: &str) -> Result<reqwest::header::HeaderValue, String> {
    let mut value = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|e| format!("Bearer credential cannot be used: {e}"))?;
    value.set_sensitive(true);
    Ok(value)
}

fn verify_request_fence() -> Result<(), String> {
    REQUEST_FENCE
        .try_with(|fence| fence.as_ref().map_or(Ok(()), RequestFence::verify))
        .unwrap_or(Ok(()))
}

impl RequestFence {
    // Handshakes and file uploads do not commit prompt admission or sent history.
    async fn verify_unsent_governance(&self) -> Result<(), String> {
        let Some(pin) = &self.governance else {
            return Ok(());
        };
        pin.pin.verify_unsent(&self.app.gcx, &pin.owner).await
    }

    fn verify_filename(&self) -> Result<(), String> {
        let Some(filename) = &self.filename else {
            return if self.goal_run.is_some() {
                Err(GOAL_RUN_PRIVACY_REFUSED.into())
            } else {
                Ok(())
            };
        };
        filename_filter::check_mcp_skill_servers(
            &self.app.gcx,
            &filename.mcp_skill_servers,
            &filename.model,
        )
        .map_err(|error| error.to_string())?;
        let destination = crate::privacy::records::provider_destination(&filename.model);
        let prompt_paths = filename.paths.iter().map(std::path::PathBuf::as_path);
        if let Some(goal) = &self.goal_run {
            let sources = goal.execution.authority.source_paths();
            return filename_filter::check_paths_with_provenance(
                &self.app.gcx,
                &destination,
                std::iter::once(goal.execution.authority.store_path())
                    .chain(sources.iter().map(std::path::PathBuf::as_path))
                    .chain(prompt_paths),
                !sources.is_empty(),
            )
            .map_err(|_| GOAL_RUN_PRIVACY_REFUSED.into());
        }
        filename_filter::check_paths(&self.app.gcx, &destination, prompt_paths)
            .map_err(|error| error.to_string())
    }
}

pub(super) const GOAL_RUN_SEND_REFUSED: &str =
    "Reply not sent: the durable goal attempt is no longer authorized.";
const GOAL_RUN_PRIVACY_REFUSED: &str =
    "Reply not sent: privacy clearance for the durable goal could not be verified.";

/// Admits the final unsent write. Returns the newest committed OAuth bearer when a
/// same-identity rotation replaced the prepared one; the caller must send with it.
async fn admit_model_send(
    progress: Option<&StreamProgress>,
    abort_flag: Option<&Arc<AtomicBool>>,
) -> Result<Option<String>, String> {
    admit_model_send_bound(progress, abort_flag, None, None).await
}

/// Admits the resend of a request that never connected. `sent_bearer` is the bearer an
/// earlier admission bound on it, if any; the newest committed one is returned when it
/// differs from the bearer the request carries.
async fn admit_model_resend(
    abort_flag: Option<&Arc<AtomicBool>>,
    sent_bearer: Option<&str>,
) -> Result<Option<String>, String> {
    AUTH_RETRY
        .scope(
            (),
            admit_model_send_bound(None, abort_flag, None, sent_bearer),
        )
        .await
}

/// `fixed_bearer`: the credential an already authenticated transport carries.
/// `sent_bearer`: the bearer a request carries after an earlier admission rebound it.
async fn admit_model_send_bound(
    progress: Option<&StreamProgress>,
    abort_flag: Option<&Arc<AtomicBool>>,
    fixed_bearer: Option<&str>,
    sent_bearer: Option<&str>,
) -> Result<Option<String>, String> {
    advance_stream_progress(progress, TurnProgressStage::Provider).await;
    let retry = AUTH_RETRY.try_with(|_| ()).is_ok();
    let scope = capture_provider_scope();
    let handoff = COUNT_HANDOFF.try_with(Clone::clone).ok().flatten();
    let fence = REQUEST_FENCE.try_with(Clone::clone).ok().flatten();
    let governance = fence.as_ref().and_then(|fence| fence.governance.as_ref());
    // Resolve once per physical attempt even if the binding bytes are unchanged: its registered
    // worktree/project mapping may have changed since the decision.
    let mut verified_binding = None;
    #[cfg(test)]
    if let Some(hook) = governance.and_then(|pin| {
        use super::generation::preamble_hooks::{self, Point};
        preamble_hooks::at(&pin.pin.chat_id, Point::BeforeProviderAdmission)
    }) {
        hook().await;
    }
    loop {
        let mut session = if let Some(scope) = &scope {
            Some(
                scope
                    .lock_for_boundary(retry, true)
                    .await
                    .map_err(String::from)?,
            )
        } else {
            None
        };
        let mut unscoped_history = None;
        let runner = fence
            .as_ref()
            .and_then(|fence| fence.runner_history.as_ref());
        let separate_runner = runner.is_some_and(|runner| {
            scope
                .as_ref()
                .is_none_or(|scope| Arc::as_ptr(&scope.session) != runner.session.as_ptr())
        });
        if scope.is_none() || separate_runner {
            if let Some(history) = fence
                .as_ref()
                .and_then(|fence| fence.history_session.as_ref())
            {
                let history = history
                    .upgrade()
                    .ok_or_else(|| ABORT_ERROR_MESSAGE.to_owned())?;
                unscoped_history = if session.is_some() {
                    match history.clone().try_lock_owned() {
                        Ok(history) => Some(history),
                        Err(_) => {
                            drop(session);
                            drop(history.lock_owned().await);
                            continue;
                        }
                    }
                } else {
                    Some(history.lock_owned().await)
                };
            }
        }
        let separate_governance = governance.is_some_and(|request| {
            !fence
                .as_ref()
                .and_then(|fence| fence.history_session.as_ref())
                .is_some_and(|history| {
                    unscoped_history.is_some() && Weak::ptr_eq(history, &request.owner)
                })
                && !scope.as_ref().is_some_and(|scope| {
                    Weak::ptr_eq(&Arc::downgrade(&scope.session), &request.owner)
                })
        });
        let governance_session = if let Some(request) = governance.filter(|_| separate_governance) {
            let owner = request.owner.upgrade().ok_or(ABORT_ERROR_MESSAGE)?;
            match owner.clone().try_lock_owned() {
                Ok(live) => Some(live),
                Err(_) => {
                    drop(unscoped_history);
                    drop(session);
                    drop(owner.lock_owned().await);
                    continue;
                }
            }
        } else {
            None
        };
        let mut runner_owner = None;
        let mut _goal_owner = None;
        if let Some((fence, goal_run)) = fence
            .as_ref()
            .and_then(|fence| fence.goal_run.as_ref().map(|goal_run| (fence, goal_run)))
        {
            let live = unscoped_history
                .as_deref()
                .or(session.as_deref())
                .ok_or(GOAL_RUN_SEND_REFUSED)?;
            if abort_requested(abort_flag) || fence.app.gcx.shutdown.is_cancelled() {
                return Err(ABORT_ERROR_MESSAGE.into());
            }
            if !goal_run.matches(live) {
                return Err(GOAL_RUN_SEND_REFUSED.into());
            }
            if let Err(error) = goal_run.execution.authority.validate().await {
                tracing::debug!(%error, "durable goal provider admission refused");
                return Err(GOAL_RUN_SEND_REFUSED.into());
            }
            let owner = fence
                .app
                .chat
                .sessions
                .owner_guard(&live.chat_id)
                .filter(|registered| registered.is_weak_owner(&goal_run.execution.owner))
                .ok_or(GOAL_RUN_SEND_REFUSED)?;
            if fence.app.gcx.shutdown.is_cancelled() || !goal_run.matches(live) {
                return Err(GOAL_RUN_SEND_REFUSED.into());
            }
            _goal_owner = Some(owner);
        } else if let Some(runner) = runner {
            let live = unscoped_history
                .as_deref()
                .or(session.as_deref())
                .ok_or(ABORT_ERROR_MESSAGE)?;
            if live.closed || live.cache_guard_reset_generation != runner.reset_generation {
                return Err("Runner history changed while preparing the request".into());
            }
            if let Some(lease) = runner.lease.as_deref() {
                let sessions = &fence.as_ref().unwrap().app.chat.sessions;
                if !live.runner_owned_by(Some(lease)) {
                    return Err("Runner no longer owns the current session".into());
                }
                runner_owner = Some(
                    sessions
                        .owner_guard(&live.thread.id)
                        .filter(|registered| registered.is_weak_owner(&runner.session))
                        .ok_or("Runner no longer owns the current session")?,
                );
                if let Some(attachment) = &runner.attachment {
                    super::worktree_lifecycle::check_unchanged_attachment(live, attachment)?;
                }
            }
        }
        let _scoped_owner = if let (Some(scope), Some(live)) = (&scope, session.as_deref()) {
            if runner_owner.is_some() && !separate_runner {
                None
            } else {
                Some(
                    scope
                        .app
                        .chat
                        .sessions
                        .owner_guard(&live.chat_id)
                        .filter(|registered| registered.is_owner(&scope.session))
                        .ok_or(super::handlers::instant_settings::SETTINGS_DISPATCH_REFUSED)?,
                )
            }
        } else {
            None
        };
        // No async work follows this governance check on the successful admission path.
        // Keep the actual prompt owner's lock through the existing admission commits.
        let _governed_owner = if let (Some(fence), Some(request)) = (&fence, governance) {
            let live = if let Some(live) = governance_session.as_deref() {
                Some(live)
            } else if fence
                .history_session
                .as_ref()
                .is_some_and(|owner| Weak::ptr_eq(owner, &request.owner))
            {
                unscoped_history.as_deref().or(session.as_deref())
            } else {
                session.as_deref()
            }
            .ok_or(ABORT_ERROR_MESSAGE)?;
            let binding = request.pin.verify_locked(live)?;
            if verified_binding.as_ref() != Some(&binding) {
                drop(_scoped_owner);
                drop(_goal_owner);
                drop(runner_owner);
                drop(governance_session);
                drop(unscoped_history);
                drop(session);
                request.pin.verify_rebound_scope(&fence.app.gcx, &binding)?;
                verified_binding = Some(binding);
                continue;
            }
            Some(
                fence
                    .app
                    .chat
                    .sessions
                    .owner_guard(&live.chat_id)
                    .filter(|registered| registered.is_weak_owner(&request.owner))
                    .ok_or(ABORT_ERROR_MESSAGE)?,
            )
        } else {
            None
        };
        if abort_requested(abort_flag) {
            return Err(ABORT_ERROR_MESSAGE.to_owned());
        }
        if let Some(fence) = &fence {
            fence.verify_filename()?;
        }
        // Keep the published tuple stable through the local admission commit,
        // but never wait on the lock protecting provider objects.
        let authority = fence.as_ref().map(|fence| fence.authority.snapshot());
        let mut rotated = None;
        if let (Some(fence), Some(authority)) = (&fence, &authority) {
            fence.verify_snapshot(authority)?;
            rotated = fence.rotated_bearer(authority, fixed_bearer, sent_bearer)?;
        }
        if let Some(history) = fence.as_ref().and_then(|fence| fence.sent_history.as_ref()) {
            let live = unscoped_history
                .as_deref_mut()
                .or(session.as_deref_mut())
                .ok_or(ABORT_ERROR_MESSAGE)?;
            let checkpoint = history
                .checkpoint_for_phase(runner.is_some_and(|runner| runner.terminal_without_tools))?;
            if live.thread.sent_provider_history.as_ref() != Some(&checkpoint) {
                live.thread.sent_provider_history = Some(checkpoint);
                live.mark_persisted_runtime_changed();
            }
        }
        if let (Some(scope), Some(session)) = (&scope, session.as_deref_mut()) {
            if let (Some(handoff), Some(fence)) = (&handoff, &fence) {
                if scope.main_request
                    && !scope.admitted.load(Ordering::Acquire)
                    && fence.goal_run.is_none()
                {
                    *handoff.0.lock().unwrap() = Some(fence.clone());
                }
            }
            scope.commit_admission_locked(session);
        }
        return Ok(rotated);
    }
}

fn invalidate_count_handoff() {
    let _ = COUNT_HANDOFF.try_with(|handoff| {
        if let Some(handoff) = handoff {
            handoff.0.lock().unwrap().take();
        }
    });
}

fn build_audited_secondary_http(
    gcx: &crate::global_context::SharedGlobalContext,
    llm_request: &LlmRequest,
    model_rec: &BaseModelRecord,
    adapter: &dyn crate::llm::adapter::LlmWireAdapter,
    adapter_settings: &AdapterSettings,
) -> Result<HttpParts, String> {
    filename_filter::check_messages(gcx, &llm_request.messages, &model_rec.id)?;
    adapter
        .build_http(llm_request, adapter_settings)
        .map_err(|error| format!("Failed to build LLM request: {error}"))
}

struct PreparedLlmStreamRequest {
    client: reqwest::Client,
    wire_format: WireFormat,
    adapter: &'static dyn crate::llm::adapter::LlmWireAdapter,
    adapter_settings: AdapterSettings,
    http_parts: Arc<HttpParts>,
    http_body: hyper::body::Bytes,
    request_model_id: String,
    request_message_count: usize,
    fence: Option<RequestFence>,
    command_credential: Option<String>,
    snapshot_for_commit: Option<(
        Arc<tokio::sync::Mutex<crate::chat::types::ChatSession>>,
        crate::chat::cache_guard::CacheGuardSnapshot,
    )>,
    header_deadline: Option<Duration>,
}

static WIRE_PREPARATION_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

#[cfg(test)]
tokio::task_local! {
    static WIRE_PREPARATION_GATE: (
        tokio::sync::mpsc::UnboundedSender<()>,
        tokio_util::sync::CancellationToken,
    );
}

async fn prepare_wire_on_worker<T: Send + 'static>(
    work: impl FnOnce(&tokio_util::sync::CancellationToken) -> Result<T, LlmStreamError>
        + Send
        + 'static,
) -> Result<T, LlmStreamError> {
    let permit = WIRE_PREPARATION_SLOTS
        .acquire()
        .await
        .map_err(|_| LlmStreamError::new("Provider wire preparation unavailable", false))?;
    let cancellation = tokio_util::sync::CancellationToken::new();
    let _cancel_on_drop = cancellation.clone().drop_guard();
    #[cfg(test)]
    let gate = WIRE_PREPARATION_GATE.try_with(Clone::clone).ok();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        #[cfg(test)]
        if let Some((entered, release)) = gate {
            let _ = entered.send(());
            tokio::runtime::Handle::current().block_on(async {
                tokio::select! { _ = release.cancelled() => {}, _ = cancellation.cancelled() => {} }
            });
        }
        check_wire_cancellation(&cancellation)?;
        work(&cancellation)
    })
    .await
    .map_err(|_| LlmStreamError::new("Provider wire preparation failed", false))?
}

fn check_wire_cancellation(
    cancellation: &tokio_util::sync::CancellationToken,
) -> Result<(), LlmStreamError> {
    if cancellation.is_cancelled() {
        return Err(LlmStreamError::new(ABORT_ERROR_MESSAGE, false));
    }
    Ok(())
}

#[cfg(test)]
async fn prepare_llm_stream_request(
    app: &AppState,
    params: &StreamRunParams,
    prepare_started_at: Option<Instant>,
    progress: Option<&StreamProgress>,
) -> Result<Option<PreparedLlmStreamRequest>, LlmStreamError> {
    verify_provider_request().await?;
    advance_stream_progress(progress, TurnProgressStage::Privacy).await;
    prepare_owned_llm_stream_request(
        app,
        params,
        params.llm_request.clone(),
        false,
        prepare_started_at,
        None,
        None,
        None,
    )
    .await
}

tokio::task_local! {
    pub(crate) static FLATTENED_CONTEXT_PATHS: Arc<[std::path::PathBuf]>;
}

async fn prepare_owned_llm_stream_request(
    app: &AppState,
    params: &StreamRunParams,
    mut request: LlmRequest,
    audit_secondary_request: bool,
    prepare_started_at: Option<Instant>,
    history_session: Option<Weak<tokio::sync::Mutex<ChatSession>>>,
    runner_history: Option<RunnerHistory>,
    governance: Option<GovernedRequest>,
) -> Result<Option<PreparedLlmStreamRequest>, LlmStreamError> {
    let partial_output_emitted = false;
    if params.goal_run.as_ref().is_some_and(|goal_run| {
        params
            .chat_id
            .as_deref()
            .is_none_or(|chat_id| !goal_run.execution.authority.controls_chat(chat_id))
            || runner_history.is_some()
            || history_session
                .as_ref()
                .is_some_and(|owner| !Weak::ptr_eq(owner, &goal_run.execution.owner))
            || capture_provider_scope().is_some_and(|scope| {
                Arc::as_ptr(&scope.session) != goal_run.execution.owner.as_ptr()
            })
    }) {
        return Err(LlmStreamError::new(GOAL_RUN_SEND_REFUSED, false));
    }
    let client = if params.goal_run.is_some() {
        app.gcx.goal_http_client().map_err(|error| {
            tracing::debug!(%error, "could not initialize the durable goal HTTP client");
            LlmStreamError::new(
                "Reply not sent: the durable goal HTTP client is unavailable.",
                false,
            )
        })?
    } else {
        app.runtime.http_client.clone()
    };
    verify_provider_request().await?;
    let provider_instance = params
        .model_rec
        .id
        .split('/')
        .next()
        .unwrap_or_default()
        .to_owned();
    let authority = app.gcx.provider_dispatch_authority.clone();
    let oauth_dispatch = OAUTH_DISPATCH.try_with(Clone::clone).ok().flatten();
    let provider_revision = oauth_dispatch
        .as_ref()
        .map(|(revision, _)| *revision)
        .or_else(|| {
            authority
                .snapshot()
                .instance(&provider_instance)
                .caps_revision
        });
    let pin = published_provider()
        .filter(|provider| provider.is_model(&params.model_rec.id))
        .unwrap_or_else(|| PublishedProvider::current(&authority.snapshot(), &params.model_rec));

    let wire_format = params.model_rec.wire_format;
    let adapter = get_adapter(wire_format);
    let history_session = runner_history
        .as_ref()
        .map(|runner| runner.session.clone())
        .or_else(|| {
            params
                .goal_run
                .as_ref()
                .map(|pin| pin.execution.owner.clone())
        })
        .or(history_session);
    let codex_developer_instructions = if request.append_only_history
        && wire_format == WireFormat::OpenaiResponses
        && is_openai_codex_chatgpt_backend(&params.model_rec)
    {
        if let Some(session) = &history_session {
            let session = session
                .upgrade()
                .ok_or_else(|| ABORT_ERROR_MESSAGE.to_owned())?;
            tokio::select! {
                biased;
                _ = wait_for_abort_signal(params.abort_token.clone()) => {
                    return Err(ABORT_ERROR_MESSAGE.to_owned().into());
                }
                live = session.lock() => Some(live.thread.codex_developer_instructions),
            }
        } else {
            None
        }
    } else {
        None
    };
    request.codex_developer_instructions = codex_developer_instructions.unwrap_or(false);

    let mut adapter_extra_headers = params.model_rec.extra_headers.clone();
    adapter_extra_headers.remove(refact_core::claude_backend::CLAUDE_TRANSPORT_HEADER);
    let litellm = is_litellm_model(&params.model_rec);
    if litellm {
        if params.model_rec.credential.is_some() {
            adapter_extra_headers.retain(|name, _| {
                !refact_providers::litellm_account::conflicts_with_command_bearer(name)
            });
        }
        adapter_extra_headers.insert(
            crate::caps::caps::MODEL_BASE_PROVIDER_HEADER.to_string(),
            "litellm".to_string(),
        );
    }
    let adapter_settings = AdapterSettings {
        api_key: params.model_rec.api_key.clone(),
        auth_token: params.model_rec.auth_token.clone(),
        endpoint: params.model_rec.endpoint.clone(),
        extra_headers: adapter_extra_headers,
        model_name: params.model_rec.name.clone(),
        supports_tools: params.supports_tools,
        supports_reasoning: params.supports_reasoning,
        reasoning_type: params.reasoning_type.clone(),
        supports_temperature: params.supports_temperature,
        supports_max_completion_tokens: params.model_rec.supports_max_completion_tokens,
        eof_is_done: params.model_rec.eof_is_done,
        native_web_search_enabled: request.native_web_search_enabled,
        supports_cache_control: params.model_rec.supports_cache_control,
    };

    let model_id = request.model_id.clone();
    let mut wire_images = refact_llm::adapter::WireImages::take_from(&mut request);
    let request_message_count = request.messages.len();
    let chat_id = params.chat_id.clone();
    let request_chat_id = chat_id.clone();
    let gcx = app.gcx.clone();
    let model = params.model_rec.clone();
    let append_only = request.append_only_history;
    let mut cache_turn = None;
    let previous_history = if append_only {
        match history_session.as_ref().and_then(Weak::upgrade) {
            Some(session) => tokio::select! {
                biased;
                _ = wait_for_abort_signal(params.abort_token.clone()) => {
                    return Err(ABORT_ERROR_MESSAGE.to_owned().into());
                }
                live = session.lock() => {
                    if wire_format == WireFormat::AnthropicMessages
                        && model.supports_cache_control
                        && !audit_secondary_request
                        && params.goal_run.is_none()
                        && params.chat_id.as_ref() == Some(&live.chat_id)
                    {
                        cache_turn = super::cache_guard::CacheGuardTurn::capture(&live);
                    }
                    live.thread.sent_provider_history.clone()
                },
            },
            None => None,
        }
    } else {
        None
    };
    let flattened_paths = FLATTENED_CONTEXT_PATHS
        .try_with(Arc::clone)
        .unwrap_or_default();
    let (mut http_parts, adapter_settings, filename, tool_order, attachment_images) = tokio::select! {
        biased;
        _ = wait_for_abort_signal(params.abort_token.clone()) => {
            return Err(LlmStreamError::new(ABORT_ERROR_MESSAGE, false));
        }
        prepared = prepare_wire_on_worker(move |cancellation| {
            filename_filter::check_paths(
                &gcx,
                &crate::privacy::records::provider_destination(&model.id),
                flattened_paths.iter().map(std::path::PathBuf::as_path),
            ).map_err(|error| error.to_string())?;
            let (mut http_parts, tool_order) = if append_only && litellm && wire_format == WireFormat::OpenaiChatCompletions {
                filename_filter::check_messages(&gcx, &request.messages, &model.id)?;
                let (parts, order) = crate::llm::adapters::openai_chat::OpenAiChatAdapter
                    .build_http_before_tool_result_order(&request, &adapter_settings, &mut wire_images)
                    .map_err(|error| format!("Failed to build LLM request: {error}"))?;
                (parts, Some(order))
            } else if audit_secondary_request {
                (build_audited_secondary_http(&gcx, &request, &model, adapter, &adapter_settings)?, None)
            } else {
                filename_filter::check_messages(&gcx, &request.messages, &model.id)?;
                let parts = adapter
                    .build_http_with_images(&request, &adapter_settings, &mut wire_images)
                    .map_err(|error| format!("Failed to build LLM request: {error}"))?;
                (parts, None)
            };
            apply_opencode_session_headers(&model, request_chat_id.as_deref(), &mut http_parts);
            check_wire_cancellation(cancellation)?;
            let filename = FilenameDispatch {
                paths: filename_filter::context_file_paths(&request.messages)
                    .map(std::path::Path::to_owned)
                    .chain(flattened_paths.iter().cloned())
                    .collect(),
                mcp_skill_servers: filename_filter::mcp_skill_servers(&request.messages),
                model: model.id,
            };
            Ok((http_parts, adapter_settings, filename, tool_order, wire_images.attachments))
        }) => prepared?,
    };
    let mut fence = RequestFence {
        app: app.clone(),
        authority,
        published_provider: Some(pin),
        reconstruction_selected: reconstruction_dispatch().map(|dispatch| dispatch.selected),
        provider_instance,
        provider_revision,
        oauth_epoch: crate::providers::oauth_refresh::model_oauth_auth_epoch(&params.model_rec),
        oauth: oauth_dispatch.map(|(_, binding)| binding),
        filename: Some(Arc::new(filename)),
        isolated_secondary: audit_secondary_request && runner_history.is_none(),
        history_session,
        runner_history,
        sent_history: None,
        goal_run: params.goal_run.clone(),
        governance,
    };
    let route = super::cache_diagnostics::sent_history_route(
        &model_id,
        &params.model_rec.name,
        wire_format,
        &http_parts.url,
    );
    let previous = previous_history.as_ref().filter(|old| old.route == route);
    let previous_len = previous.map_or(0, |old| old.len);
    let image_start = previous.and_then(|old| old.image_projection_start);
    let start = image_start.unwrap_or(previous_len);
    // Durable runs send images only through the fenced prompt, not a separate upload.
    let allow_uploads = params.goal_run.is_none()
        && !audit_secondary_request
        && model_id == params.model_rec.id
        && super::supports_image_file_upload(&params.model_rec);
    let mutated = if let Some(id) = chat_id.as_deref() {
        let authorize = || async {
            verify_provider_request().await?;
            fence
                .verify_unsent_governance()
                .await
                .map_err(LlmStreamError::scoped_refusal)?;
            fence.verify()?;
            fence.verify_filename()?;

            if abort_requested(params.abort_flag.as_ref()) {
                return Err(ABORT_ERROR_MESSAGE.to_owned().into());
            }
            if let Some(budget) = &params.recovery_budget {
                budget.check()?;
            }
            Ok(())
        };
        tokio::select! {
            biased;
            _ = wait_for_abort_signal(params.abort_token.clone()) => {
                return Err(LlmStreamError::new(ABORT_ERROR_MESSAGE, false));
            }
            result = super::image_dispatch::project(
                app, id, wire_format, &mut http_parts, start, previous_len,
                &attachment_images, allow_uploads, authorize,
            ) => result?,
        }
    } else {
        false
    };
    let record_history = append_only && fence.history_session.is_some();
    let logging_id = model_id.clone();
    let (mut http_parts, http_body, estimated_wire_size, sent_history) = tokio::select! {
        biased;
        _ = wait_for_abort_signal(params.abort_token.clone()) => {
            return Err(LlmStreamError::new(ABORT_ERROR_MESSAGE, false));
        }
        prepared = prepare_wire_on_worker(move |cancellation| {
            if let Some(order) = &tool_order {
                order.apply(&mut http_parts);
            }
            let sent_history = if record_history {
                let prepared = super::cache_diagnostics::prepare_sent_history(
                    route, &http_parts.body, wire_format, litellm,
                    || check_wire_cancellation(cancellation).map_err(String::from),
                )?;
                Some(Arc::new(prepared.with_image_projection_start(image_start.or(mutated.then_some(start)))))
            } else {
                None
            };
            check_wire_cancellation(cancellation)?;
            crate::chat::cache_diagnostics::log_provider_request_hashes(
                chat_id.as_deref(), &logging_id, &http_parts.body,
            );
            let estimated_size = prepare_started_at.map(|_| json_value_size_estimate(&http_parts.body) as u64);
            check_wire_cancellation(cancellation)?;
            let http_body = serde_json::to_vec(&http_parts.body)
                .map_err(|error| LlmStreamError::new(format!("Failed to serialize LLM request: {error}"), false))?;
            Ok((http_parts, hyper::body::Bytes::from(http_body), estimated_size, sent_history))
        }) => prepared?,
    };
    fence.sent_history = sent_history;
    if fence.sent_history.is_some() && fence.runner_history.is_none() {
        let owner = fence
            .history_session
            .as_ref()
            .and_then(Weak::upgrade)
            .ok_or_else(|| ABORT_ERROR_MESSAGE.to_owned())?;
        let scope = capture_provider_scope();
        let live = if let Some(scope) = scope
            .as_ref()
            .filter(|scope| Arc::ptr_eq(&scope.session, &owner))
        {
            scope.lock_for_boundary(false, true).await?
        } else {
            tokio::select! {
                biased;
                _ = wait_for_abort_signal(params.abort_token.clone()) => return Err(ABORT_ERROR_MESSAGE.to_owned().into()),
                live = owner.lock() => live,
            }
        };
        if abort_requested(params.abort_flag.as_ref()) {
            return Err(ABORT_ERROR_MESSAGE.to_owned().into());
        }
        if fence
            .goal_run
            .as_ref()
            .is_some_and(|pin| !pin.matches(&live))
        {
            return Err(GOAL_RUN_SEND_REFUSED.to_owned().into());
        }
    }
    let mut snapshot_for_commit = None;

    if let Some(turn) = cache_turn {
        let session_arc = fence
            .history_session
            .as_ref()
            .and_then(Weak::upgrade)
            .ok_or_else(|| ABORT_ERROR_MESSAGE.to_owned())?;
        let outcome = tokio::select! {
            biased;
            _ = wait_for_abort_signal(params.abort_token.clone()) => {
                return Err(LlmStreamError::new(ABORT_ERROR_MESSAGE, partial_output_emitted));
            }
            res = super::cache_guard::check_or_pause_cache_guard_for_run(
                app, &session_arc, &model_id, &http_parts.body, &turn,
            ) => res.map_err(|e| LlmStreamError::new(e, partial_output_emitted))?,
        };
        match outcome {
            crate::chat::cache_guard::CacheGuardOutcome::Pass(snapshot) => {
                snapshot_for_commit = snapshot.map(|snapshot| (session_arc, snapshot));
            }
            crate::chat::cache_guard::CacheGuardOutcome::Paused {
                ..
            } => {
                tracing::info!("Generation paused by cache guard");
                return Ok(None);
            }
        }
    }

    if http_parts.url.is_empty() {
        return Err(LlmStreamError::new(
            "LLM endpoint URL is empty",
            partial_output_emitted,
        ));
    }

    if let Some(budget) = &params.recovery_budget {
        budget
            .check()
            .map_err(|error| LlmStreamError::new(error, partial_output_emitted))?;
    }
    verify_provider_request().await?;
    fence.verify()?;
    let command_credential = tokio::select! {
        biased;
        _ = wait_for_abort_signal(params.abort_token.clone()) => {
            return Err(LlmStreamError::new(ABORT_ERROR_MESSAGE, partial_output_emitted));
        }
        result = crate::providers::runtime_credential::resolve_checked(&params.model_rec) => result,
    }
    .map_err(|error| match error {
        crate::providers::runtime_credential::CredentialError::Admission(error) => error,
        crate::providers::runtime_credential::CredentialError::Credential(message) => {
            LlmStreamError::new(message, partial_output_emitted)
        }
    })?;
    if let Some(value) = command_credential.as_deref() {
        set_bearer_authorization_header(&mut http_parts.headers, value)
            .map_err(|error| LlmStreamError::new(error, partial_output_emitted))?;
    }
    tracing::debug!(
        url = %http_parts.url,
        model = %model_id,
        messages_count = request_message_count,
        "LLM streaming request"
    );

    if let Some(started_at) = prepare_started_at {
        perf_diagnostics::record(
            PerfComponent::StreamPrepare,
            params.chat_id.as_deref(),
            PerfOutcome::Success,
            started_at
                .elapsed()
                .as_micros()
                .try_into()
                .unwrap_or(u64::MAX),
            estimated_wire_size,
            Some(request_message_count as u64),
            None,
        );
    }

    let header_deadline = llm_http_header_deadline(&params.model_rec, &http_parts.url);
    Ok(Some(PreparedLlmStreamRequest {
        client,
        wire_format,
        adapter,
        adapter_settings,
        http_parts: Arc::new(http_parts),
        http_body,
        request_model_id: model_id,
        request_message_count,
        fence: Some(fence),
        command_credential,
        snapshot_for_commit,
        header_deadline,
    }))
}

async fn try_openai_codex_websocket<C: StreamCollector>(
    app: &AppState,
    params: &StreamRunParams,
    prepared: &PreparedLlmStreamRequest,
    collector: &mut C,
    progress: Option<&StreamProgress>,
) -> Result<Option<LlmStreamOutcome>, LlmStreamError> {
    let http_parts = &prepared.http_parts;
    let snapshot_for_commit = &prepared.snapshot_for_commit;
    let mut codex_http_fallback_reason: Option<String> = None;
    if params.allow_websocket {
        if let Some(websocket_endpoint) = openai_codex_websocket_endpoint(&params.model_rec) {
            let connect_timeout = Duration::from_secs(15);
            let mut partial = false;
            let mut result = run_codex_websocket_job(
                app,
                params,
                &websocket_endpoint,
                copy_http_parts(http_parts),
                connect_timeout,
                progress,
                collector,
                &mut partial,
            )
            .await;
            if let Some(status) = result.as_ref().err().and_then(|error| {
                (!partial)
                    .then(|| openai_codex_websocket_auth_rejection_status(error))
                    .flatten()
            }) {
                invalidate_count_handoff();
                if let Some(receipt) = refresh_oauth_after_rejection(app, params, status).await? {
                    if let Some(budget) = &params.recovery_budget {
                        budget.start_recovery();
                    }
                    receipt.ensure_current(&app.gcx).await?;
                    let mut retry_fence = prepared.fence.clone();
                    if let Some(fence) = &mut retry_fence {
                        fence.rebind_oauth(&receipt);
                    }
                    let mut retry_parts = copy_http_parts(http_parts);
                    set_oauth_retry_headers(&mut retry_parts.headers, &receipt.model)?;
                    let mut retry_params = params.clone();
                    retry_params.model_rec = receipt.model;
                    result = AUTH_RETRY
                        .scope(
                            (),
                            REQUEST_FENCE.scope(
                                retry_fence,
                                run_codex_websocket_job(
                                    app,
                                    &retry_params,
                                    &websocket_endpoint,
                                    retry_parts,
                                    connect_timeout,
                                    progress,
                                    collector,
                                    &mut partial,
                                ),
                            ),
                        )
                        .await;
                }
            }
            let results = result.map_err(|error| LlmStreamError::new(error, partial))?;
            if let Some(budget) = &params.recovery_budget {
                budget.check()?;
            }
            commit_cache_guard_snapshot_if_needed(
                app,
                &prepared.request_model_id,
                snapshot_for_commit.clone(),
            )
            .await;
            return Ok(Some(LlmStreamOutcome::Choices(results)));
        } else if is_openai_codex_chatgpt_backend(&params.model_rec) {
            codex_http_fallback_reason = Some("websocket_endpoint_missing".to_string());
        }
    } else if is_openai_codex_chatgpt_backend(&params.model_rec) {
        codex_http_fallback_reason = Some("websocket_not_allowed".to_string());
    }

    if is_openai_codex_chatgpt_backend(&params.model_rec) {
        tracing::info!(
            reason = codex_http_fallback_reason
                .as_deref()
                .unwrap_or("websocket_not_attempted"),
            model = %prepared.request_model_id,
            messages_count = prepared.request_message_count,
            body_bytes = json_value_size_estimate(&http_parts.body),
            "OpenAI Codex HTTP SSE request starting"
        );
    }

    Ok(None)
}

#[derive(Clone)]
struct ClaudeAwsFraming;

async fn send_claude_cloud_request_with_progress(
    params: &StreamRunParams,
    prepared: &PreparedLlmStreamRequest,
    config: &refact_core::claude_backend::ClaudeTransportConfig,
    progress: Option<&StreamProgress>,
) -> Result<reqwest::Response, String> {
    let send = async {
        verify_request_fence()?;
        let shared_parts = prepared.http_parts.clone();
        let mut parts = prepare_wire_on_worker(move |cancellation| {
            check_wire_cancellation(cancellation)?;
            Ok(copy_http_parts(&shared_parts))
        })
        .await
        .map_err(String::from)?;
        if is_claude_console_oauth(config) {
            if let Some(token) = config.auth_token.as_deref() {
                set_bearer_authorization_header(&mut parts.headers, token)?;
            }
        }
        verify_provider_request().await?;
        if abort_requested(params.abort_flag.as_ref()) {
            return Err(ABORT_ERROR_MESSAGE.to_string());
        }
        if capture_provider_scope().is_some()
            && !super::handlers::instant_settings::guarded_claude_transport_allowed(config)
        {
            return Err("Managed cloud credentials are not supported for this reply".into());
        }
        let request = refact_claude_cloud::prepare_attempt(
            parts.url,
            parts.headers,
            parts.body,
            &params.model_rec.name,
            true,
            config,
        )
        .await?;
        reserve_model_send(params.recovery_budget.as_ref())?;
        #[cfg(test)]
        let captured = (request.url.clone(), request.body_bytes.clone());
        let aws = matches!(
            request.framing,
            refact_claude_cloud::ResponseFraming::AwsEventStream
        );
        let mut request = prepared
            .client
            .post(request.url)
            .headers(request.headers)
            .body(request.body_bytes)
            .build()
            .map_err(|error| format!("LLM request failed: {error}"))?;
        // Console OAuth sends the bearer unchanged in `Authorization`; bind the newest.
        let bound = admit_model_send(progress, params.abort_flag.as_ref()).await?;
        if let Some(bearer) = &bound {
            set_bearer_authorization_header(request.headers_mut(), bearer)?;
        }
        if let Some(progress) = progress {
            progress.mark_timing(super::request_timing::Stage::ProviderSend);
        }
        // The hook observes the headers as sent, after the bearer is bound.
        #[cfg(test)]
        let captured = (captured.0, request.headers().clone(), captured.1);
        #[cfg(test)]
        if let Ok(response) = claude_cloud_tests::REQUEST_HOOK.try_with(|hook| {
            let mut hook = hook.borrow_mut();
            hook.requests.push(captured);
            hook.responses
                .pop_front()
                .expect("unexpected cloud request")
        }) {
            return Ok(response);
        }
        let timeout = llm_http_header_deadline(&params.model_rec, request.url().as_str());
        let mut response = with_response_header_deadline(timeout, async {
            let retry = request.try_clone();
            let mut result = prepared.client.execute(request).await;
            if result.as_ref().is_err_and(reqwest::Error::is_connect) {
                if let Some(mut retry) = retry {
                    invalidate_count_handoff();
                    let rebound =
                        admit_model_resend(params.abort_flag.as_ref(), bound.as_deref()).await?;
                    if let Some(bearer) = rebound {
                        set_bearer_authorization_header(retry.headers_mut(), &bearer)?;
                    }
                    result = prepared.client.execute(retry).await;
                }
            }
            result.map_err(transport_request_error)
        })
        .await?;
        if aws {
            response.extensions_mut().insert(ClaudeAwsFraming);
        }
        Ok::<_, String>(response)
    };
    tokio::select! {
        biased;
        _ = wait_for_abort_signal(params.abort_token.clone()) => Err(ABORT_ERROR_MESSAGE.to_string()),
        result = send => result,
    }
}

#[cfg(test)]
async fn send_http_stream_request(
    app: &AppState,
    params: &StreamRunParams,
    prepared: &mut PreparedLlmStreamRequest,
) -> Result<(reqwest::Response, Option<Instant>), LlmStreamError> {
    let response = send_http_stream_request_with_progress(app, params, prepared, None).await?;
    Ok((response.response, response.request_sent_at))
}

struct HttpStreamResponse {
    response: reqwest::Response,
    request_sent_at: Option<Instant>,
    /// Losing this accepted response is not evidence that its prompt can be sent again.
    delivery_fenced: bool,
}

fn claude_transport_config(
    model: &BaseModelRecord,
    guarded: bool,
) -> Result<Option<refact_core::claude_backend::ClaudeTransportConfig>, LlmStreamError> {
    use refact_core::claude_backend::{ClaudeTransportConfig, CLAUDE_TRANSPORT_HEADER};

    let Some(raw) = model.extra_headers.get(CLAUDE_TRANSPORT_HEADER) else {
        return Ok(None);
    };
    let invalid = || LlmStreamError::new("Invalid internal Claude transport configuration", false);
    let config = serde_json::from_str::<ClaudeTransportConfig>(raw).map_err(|_| invalid())?;
    if guarded {
        let tag: serde_json::Value = serde_json::from_str(raw).map_err(|_| invalid())?;
        if tag.get("backend").is_none() {
            return Err(invalid());
        }
    }
    if guarded && !super::handlers::instant_settings::guarded_claude_transport_allowed(&config) {
        return Err(LlmStreamError::new(
            "Managed cloud credentials are not supported for this reply",
            false,
        ));
    }
    Ok(Some(config))
}

async fn send_http_stream_request_with_progress(
    app: &AppState,
    params: &StreamRunParams,
    prepared: &mut PreparedLlmStreamRequest,
    progress: Option<&StreamProgress>,
) -> Result<HttpStreamResponse, LlmStreamError> {
    if !prepared
        .fence
        .as_ref()
        .map_or(params.goal_run.is_none(), |fence| {
            fence.matches_goal_run(params)
        })
    {
        return Err(LlmStreamError::new(GOAL_RUN_SEND_REFUSED, false));
    }
    let snapshot_for_commit = prepared.snapshot_for_commit.clone();
    let registry = app.model.providers.as_ref();
    let quota_source = xai_oauth_instance_id(&params.model_rec).map(|id| (registry, id));
    let mut rejected_command_credential: Option<String> = None;
    let partial_output_emitted = false;
    let request_sent_at = perf_diagnostics::is_enabled().then(Instant::now);
    let scoped_send = capture_provider_scope().is_some();
    let cloud_config = claude_transport_config(&params.model_rec, scoped_send)?;
    let (mut response, quota_origin) = REQUEST_FENCE
        .scope(prepared.fence.clone(), async {
            if let Some(config) = cloud_config.as_ref() {
                send_claude_cloud_request_with_progress(params, prepared, config, progress)
                    .await
                    .map(|response| (response, None))
            } else if let Err(error) = reserve_model_send(params.recovery_budget.as_ref()) {
                Err(error)
            } else {
                send_llm_http_stream_attempts(
                    prepared,
                    params,
                    prepared.http_parts.headers.clone(),
                    progress,
                    quota_source,
                )
                .await
            }
        })
        .await
        .map_err(|error| LlmStreamError::new(error, partial_output_emitted))?;
    let mut command_credential = prepared.command_credential.clone();
    let http_parts = &prepared.http_parts;
    let provider_ttft_started_at = request_sent_at;
    if let Some(started_at) = request_sent_at {
        perf_diagnostics::record(
            PerfComponent::StreamRequestSend,
            params.chat_id.as_deref(),
            PerfOutcome::Success,
            started_at
                .elapsed()
                .as_micros()
                .try_into()
                .unwrap_or(u64::MAX),
            None,
            None,
            None,
        );
    }
    capture_xai_oauth_rate_limit_headers(
        registry,
        quota_origin,
        response.url(),
        response.headers(),
    )
    .await;
    let mut status = response.status();
    if status == reqwest::StatusCode::UNAUTHORIZED
        || (!scoped_send && status == reqwest::StatusCode::FORBIDDEN)
    {
        invalidate_count_handoff();
        if let Some(budget) = &params.recovery_budget {
            budget.start_recovery();
        }
        if let Some(rejected_value) = command_credential.as_deref() {
            verify_provider_retry().await?;
            if let Some(fence) = &prepared.fence {
                fence.verify()?;
            }
            let refreshed = tokio::select! {
                biased;
                _ = wait_for_abort_signal(params.abort_token.clone()) => {
                    return Err(LlmStreamError::new(ABORT_ERROR_MESSAGE, partial_output_emitted));
                }
                result = crate::providers::runtime_credential::refresh_after_rejection_checked(&params.model_rec, rejected_value) => result,
            }
            .map_err(|error| match error {
                crate::providers::runtime_credential::CredentialError::Admission(error) => error,
                crate::providers::runtime_credential::CredentialError::Credential(message) => {
                    LlmStreamError::new(message, partial_output_emitted)
                }
            })?
            .ok_or_else(|| {
                LlmStreamError::new(
                    "Command credential refresh was unavailable",
                    partial_output_emitted,
                )
            })?;
            rejected_command_credential = command_credential.replace(refreshed);
        }
        if let Some(retry_value) = command_credential
            .as_deref()
            .filter(|_| rejected_command_credential.is_some())
        {
            let mut headers = http_parts.headers.clone();
            set_bearer_authorization_header(&mut headers, retry_value)
                .map_err(|error| LlmStreamError::new(error, partial_output_emitted))?;
            reserve_model_send(params.recovery_budget.as_ref())
                .map_err(|error| LlmStreamError::new(error, partial_output_emitted))?;
            let (retry_response, quota_origin) = AUTH_RETRY
                .scope(
                    (),
                    REQUEST_FENCE.scope(
                        prepared.fence.clone(),
                        send_llm_http_stream_attempts(
                            prepared,
                            params,
                            headers,
                            progress,
                            quota_source,
                        ),
                    ),
                )
                .await
                .map_err(|error| LlmStreamError::new(error, partial_output_emitted))?;
            response = retry_response;
            capture_xai_oauth_rate_limit_headers(
                registry,
                quota_origin,
                response.url(),
                response.headers(),
            )
            .await;
            status = response.status();
        }
        if command_credential.is_none() {
            if let Some(receipt) = refresh_oauth_after_rejection(app, params, status).await? {
                let mut retry_fence = prepared.fence.clone();
                if let Some(fence) = &mut retry_fence {
                    fence.rebind_oauth(&receipt);
                }
                let retry = async {
                    receipt.ensure_current(&app.gcx).await?;
                    if let Some(config) = receipt
                        .model
                        .extra_headers
                        .get(refact_core::claude_backend::CLAUDE_TRANSPORT_HEADER)
                    {
                        let config = serde_json::from_str(config)
                            .map_err(|_| "Invalid internal Claude transport configuration")?;
                        let response = send_claude_cloud_request_with_progress(
                            params, prepared, &config, progress,
                        )
                        .await?;
                        return Ok((response, None));
                    }
                    let mut headers = http_parts.headers.clone();
                    set_oauth_retry_headers(&mut headers, &receipt.model)?;
                    reserve_model_send(params.recovery_budget.as_ref())?;
                    send_llm_http_stream_attempts(prepared, params, headers, progress, quota_source)
                        .await
                };
                let (retried, quota_origin) = AUTH_RETRY
                    .scope((), REQUEST_FENCE.scope(retry_fence, retry))
                    .await?;
                response = retried;
                capture_xai_oauth_rate_limit_headers(
                    registry,
                    quota_origin,
                    response.url(),
                    response.headers(),
                )
                .await;
                status = response.status();
            }
        }
    }
    let provider_current = prepared.fence.as_ref().is_none_or(|fence| {
        registry
            .try_read()
            .is_ok_and(|providers| fence.verify_locked(&providers).is_ok())
    });
    if provider_current {
        capture_litellm_response_headers(
            app,
            &params.model_rec,
            &http_parts.url,
            command_credential
                .as_deref()
                .unwrap_or(&params.model_rec.api_key),
            response.headers(),
        )
        .await;
    }
    if scoped_send && status.is_redirection() {
        return Err(LlmStreamError::new(
            "Provider redirect refused: destination changed",
            false,
        ));
    }
    if !status.is_success() {
        let retry_after_ms = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_retry_after_ms);
        let text = tokio::select! {
            body = read_error_body_bounded(response) => body,
            _ = wait_for_abort_signal(params.abort_token.clone()) => {
                return Err(LlmStreamError::new(ABORT_ERROR_MESSAGE, partial_output_emitted));
            }
        };
        if should_commit_cache_guard_after_http_success(status, &text) {
            commit_cache_guard_snapshot_if_needed(
                app,
                &prepared.request_model_id,
                snapshot_for_commit,
            )
            .await;
        }
        let text = crate::providers::runtime_credential::redact(
            text,
            rejected_command_credential.as_deref(),
        );
        let mut message =
            format_llm_error_body(&format!("{}", status), &text, command_credential.as_deref());
        if let Some(delay) = retry_after_ms {
            message.push_str(&format!(" [retry_after_ms={delay}]"));
        }
        return Err(LlmStreamError::new(message, partial_output_emitted));
    }

    commit_cache_guard_snapshot_if_needed(app, &prepared.request_model_id, snapshot_for_commit)
        .await;

    Ok(HttpStreamResponse {
        response,
        request_sent_at: provider_ttft_started_at,
        delivery_fenced: scoped_send
            || params.goal_run.is_some()
            || reconstruction_delivery_fenced(),
    })
}

async fn consume_llm_stream_response<C: StreamCollector>(
    response: HttpStreamResponse,
    adapter: &'static dyn crate::llm::adapter::LlmWireAdapter,
    adapter_settings: &AdapterSettings,
    params: &StreamRunParams,
    collector: &mut C,
    partial_output_emitted: &mut bool,
) -> Result<LlmStreamOutcome, LlmStreamError> {
    let delivery_fenced = response.delivery_fenced;
    let provider_ttft_started_at = response.request_sent_at;
    let response = response.response;
    let wire_format = params.model_rec.wire_format;
    let mut tracking_collector = PartialOutputCollector {
        collector,
        partial_output_emitted,
        made_progress: false,
    };

    let bedrock = response.extensions().get::<ClaudeAwsFraming>().is_some();
    if wire_format == WireFormat::OllamaNative || bedrock {
        return run_llm_ndjson_request(
            response,
            adapter,
            &params.model_rec.auth_token,
            params.abort_flag.clone(),
            params.abort_token.clone(),
            &mut tracking_collector,
            provider_ttft_started_at,
            params.chat_id.as_deref(),
            bedrock,
            delivery_fenced,
        )
        .await
        .map_err(|e| LlmStreamError::new(e, *tracking_collector.partial_output_emitted))
        .map(LlmStreamOutcome::Choices);
    }

    let mut stream = response_stream_with_timing(response).eventsource();
    let mut accumulators: Vec<ChoiceAccumulator> = vec![ChoiceAccumulator::default()];
    let mut stream_done = false;
    let mut provider_ttft_recorded = false;
    let mut deadlines = StreamDeadlines::new(crate::runtime_settings::subscribe_stream_timeouts());
    let aborted = wait_for_abort_signal(params.abort_token.clone());
    tokio::pin!(aborted);

    loop {
        if stream_done {
            break;
        }
        // Once output was emitted the partial flag already blocks retries. Keep the
        // sanitized cause rather than replacing it with the unknown-delivery diagnostic.
        let delivery_ambiguous = delivery_fenced && !*tracking_collector.partial_output_emitted;
        let event = tokio::select! {
            biased;
            _ = &mut aborted => {
                return Err(LlmStreamError::new(
                    ABORT_ERROR_MESSAGE,
                    *tracking_collector.partial_output_emitted,
                ));
            }
            total = deadlines.expired() => {
                return Err(LlmStreamError::new(
                    lost_prompt_response(delivery_ambiguous, if total { "LLM stream timeout" } else { "LLM stream stalled" }),
                    *tracking_collector.partial_output_emitted,
                ));
            }
            maybe_event = stream.next() => {
                match maybe_event {
                    Some(Ok(ev)) => ev,
                    Some(Err(e)) => {
                        return Err(LlmStreamError::new(
                            lost_prompt_response(delivery_ambiguous, crate::chat::diagnostics::safe_provider_error_diagnostic(&format!("Stream error: {e}"))),
                            *tracking_collector.partial_output_emitted,
                        ));
                    }
                    None => {
                        if !stream_done && !adapter_settings.eof_is_done {
                            if !should_finish_on_anthropic_stop_reason_eof(wire_format, &accumulators) {
                                return Err(LlmStreamError::new(
                                    lost_prompt_response(delivery_ambiguous, INCOMPLETE_STREAM),
                                    *tracking_collector.partial_output_emitted,
                                ));
                            }
                        }
                        break;
                    }
                }
            }
        };
        stream_done = process_stream_event_data(
            adapter,
            &params.model_rec.auth_token,
            &event.data,
            &mut accumulators,
            &mut tracking_collector,
            false,
        )
        .map_err(|e| LlmStreamError::new(e, *tracking_collector.partial_output_emitted))?;
        if std::mem::take(&mut tracking_collector.made_progress) {
            deadlines.progress();
        }
        if !provider_ttft_recorded {
            if let Some(started_at) = provider_ttft_started_at {
                perf_diagnostics::record(
                    PerfComponent::StreamProviderTtft,
                    params.chat_id.as_deref(),
                    PerfOutcome::Success,
                    started_at
                        .elapsed()
                        .as_micros()
                        .try_into()
                        .unwrap_or(u64::MAX),
                    None,
                    None,
                    None,
                );
            }
            provider_ttft_recorded = true;
        }
    }

    let results = finalize_accumulators(accumulators, &mut tracking_collector);
    Ok(LlmStreamOutcome::Choices(results))
}

pub async fn run_llm_stream<C: StreamCollector>(
    app: AppState,
    params: StreamRunParams,
    collector: &mut C,
) -> Result<LlmStreamOutcome, LlmStreamError> {
    run_llm_stream_checked(app, params, collector, None, None, true, None, None, None).await
}

pub(crate) async fn run_subchat_llm_stream<C: StreamCollector>(
    app: AppState,
    params: StreamRunParams,
    collector: &mut C,
    history: Option<RunnerHistory>,
    governance: Option<GovernedRequest>,
) -> Result<LlmStreamOutcome, LlmStreamError> {
    run_llm_stream_checked(
        app, params, collector, None, None, true, None, history, governance,
    )
    .await
}

#[cfg(test)]
pub(super) async fn run_llm_stream_with_prepare_started<C: StreamCollector>(
    app: AppState,
    params: StreamRunParams,
    collector: &mut C,
    prepare_started_at: Option<Instant>,
    progress: Option<StreamProgress>,
    history_session: Option<Weak<tokio::sync::Mutex<ChatSession>>>,
) -> Result<LlmStreamOutcome, LlmStreamError> {
    run_governed_chat_stream(
        app,
        params,
        collector,
        prepare_started_at,
        progress,
        history_session,
        None,
    )
    .await
}

pub(super) async fn run_governed_chat_stream<C: StreamCollector>(
    app: AppState,
    params: StreamRunParams,
    collector: &mut C,
    prepare_started_at: Option<Instant>,
    progress: Option<StreamProgress>,
    history_session: Option<Weak<tokio::sync::Mutex<ChatSession>>>,
    governance: Option<GovernedRequest>,
) -> Result<LlmStreamOutcome, LlmStreamError> {
    run_llm_stream_checked(
        app,
        params,
        collector,
        prepare_started_at,
        progress,
        false,
        history_session,
        None,
        governance,
    )
    .await
}

async fn run_llm_stream_checked<C: StreamCollector>(
    app: AppState,
    params: StreamRunParams,
    collector: &mut C,
    prepare_started_at: Option<Instant>,
    progress: Option<StreamProgress>,
    audit_secondary_request: bool,
    history_session: Option<Weak<tokio::sync::Mutex<ChatSession>>>,
    runner_history: Option<RunnerHistory>,
    governance: Option<GovernedRequest>,
) -> Result<LlmStreamOutcome, LlmStreamError> {
    let budget = params.recovery_budget.clone();
    let shutdown = app.gcx.shutdown.clone();
    let cancellation = params.abort_token.clone();
    let mut partial = false;
    let result = {
        let mut tracking = PartialOutputCollector {
            collector,
            partial_output_emitted: &mut partial,
            made_progress: false,
        };
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => Err(LlmStreamError::new(ABORT_ERROR_MESSAGE, false)),
            _ = wait_for_abort_signal(cancellation) => Err(LlmStreamError::new(ABORT_ERROR_MESSAGE, false)),
            error = wait_for_recovery_stop(budget) => Err(LlmStreamError::new(error, false)),
            result = Box::pin(run_llm_stream_with_prepare_started_inner(
                app, params, &mut tracking, prepare_started_at, progress, audit_secondary_request, history_session, runner_history, governance,
            )) => result,
        }
    };
    result.map_err(|mut error| {
        error.partial_output_emitted |= partial;
        error
    })
}

async fn run_llm_stream_with_prepare_started_inner<C: StreamCollector>(
    app: AppState,
    params: StreamRunParams,
    collector: &mut C,
    prepare_started_at: Option<Instant>,
    progress: Option<StreamProgress>,
    audit_secondary_request: bool,
    history_session: Option<Weak<tokio::sync::Mutex<ChatSession>>>,
    runner_history: Option<RunnerHistory>,
    governance: Option<GovernedRequest>,
) -> Result<LlmStreamOutcome, LlmStreamError> {
    let mut partial_output_emitted = false;
    if params.llm_request.params.n.unwrap_or(1) != 1 {
        return Err(LlmStreamError::new(
            "Streaming with n > 1 is not supported",
            partial_output_emitted,
        ));
    }

    verify_provider_request().await?;
    if capture_provider_scope().is_some() {
        claude_transport_config(&params.model_rec, true)?;
    }
    let mut params = params;
    let request = std::mem::replace(
        &mut params.llm_request,
        LlmRequest::new(String::new(), Vec::new()),
    );
    advance_stream_progress(progress.as_ref(), TurnProgressStage::Privacy).await;
    let authority = &app.gcx.provider_dispatch_authority;
    let mut pin = published_provider();
    if let Some(provider) = &pin {
        // The enclosing request authorizes only the selected provider model.
        // Even an alias resolving to a different provider model must not rebind it.
        if !provider.is_model(&params.model_rec.id)
            || provider.model != crate::caps::provider_model_id(&params.model_rec)
        {
            return Err(LlmStreamError::scoped_refusal(provider.refusal.into()));
        }
        provider
            .verify_published(authority)
            .map_err(LlmStreamError::scoped_refusal)?;
    } else {
        let published = app.gcx.published_chat_caps.load_full();
        if let Some(mut provider) =
            PublishedProvider::for_record(&params.model_rec, published.as_deref())
        {
            if provider.establish(authority).is_err() {
                let published = published.ok_or_else(|| PROVIDER_CHANGED.to_owned())?;
                let (committed, current) =
                    committed_chat_model(&app.gcx, &params.model_rec, &published)?;
                params.model_rec = committed.base.clone();
                provider = current;
            }
            pin = Some(provider);
        }
    }
    let model_pinned = pin.is_some();
    let receipt = tokio::select! {
        biased;
        _ = wait_for_abort_signal(params.abort_token.clone()) => {
            return Err(LlmStreamError::new(ABORT_ERROR_MESSAGE, false));
        }
        result = async {
            if model_pinned {
                crate::providers::oauth_refresh::prepare_pinned_oauth_dispatch_receipt(&app.gcx, &params.model_rec).await
            } else {
                crate::providers::oauth_refresh::prepare_oauth_dispatch_receipt(&app.gcx, &params.model_rec).await
            }
        } => result?,
    };
    let pinned = receipt.as_ref().map(|receipt| {
        (
            receipt.structural_revision(),
            OAuthBinding::from_receipt(receipt),
        )
    });
    if let Some(receipt) = receipt {
        receipt.ensure_current(&app.gcx).await?;
        params.model_rec = receipt.model;
    }
    // Keep the large preparation future out of the nested task-local values.
    let prepare = Box::pin(prepare_owned_llm_stream_request(
        &app,
        &params,
        request,
        audit_secondary_request,
        prepare_started_at,
        history_session,
        runner_history,
        governance,
    ));
    let Some(mut prepared) = PUBLISHED_PROVIDER
        .scope(pin, OAUTH_DISPATCH.scope(pinned, prepare))
        .await?
    else {
        return Ok(LlmStreamOutcome::PausedForCacheGuard);
    };
    if let Some(outcome) = REQUEST_FENCE
        .scope(
            prepared.fence.clone(),
            try_openai_codex_websocket(&app, &params, &prepared, collector, progress.as_ref()),
        )
        .await?
    {
        return Ok(outcome);
    }
    let response =
        send_http_stream_request_with_progress(&app, &params, &mut prepared, progress.as_ref())
            .await?;
    consume_llm_stream_response(
        response,
        prepared.adapter,
        &prepared.adapter_settings,
        &params,
        collector,
        &mut partial_output_emitted,
    )
    .await
}

/// Merges incoming thinking blocks into the accumulator, deduplicating by:
/// 1. `id` field (if present)
/// 2. `(type, index)` pair (Anthropic signature deltas)
/// 3. `(type, signature)` pair (LiteLLM blocks without index)
///
/// When a duplicate is found, reasoning and thinking blocks are enriched with
/// all non-null incoming fields. Signatures use the latest incoming value.
pub(crate) fn merge_thinking_blocks(
    dst: &mut Vec<serde_json::Value>,
    incoming: Vec<serde_json::Value>,
) {
    for block in incoming {
        let block_type = block.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let block_id = block.get("id").and_then(|v| v.as_str());
        let block_index = block.get("index").and_then(|v| v.as_u64());
        let block_sig = block.get("signature").and_then(|v| v.as_str());

        let existing_idx = if let Some(id) = block_id {
            dst.iter()
                .position(|b| b.get("id").and_then(|v| v.as_str()) == Some(id))
        } else if let Some(idx) = block_index {
            dst.iter().position(|b| {
                b.get("type").and_then(|v| v.as_str()).unwrap_or("") == block_type
                    && b.get("index").and_then(|v| v.as_u64()) == Some(idx)
            })
        } else if let Some(sig) = block_sig {
            dst.iter().position(|b| {
                b.get("type").and_then(|v| v.as_str()).unwrap_or("") == block_type
                    && b.get("signature").and_then(|v| v.as_str()) == Some(sig)
            })
        } else {
            None
        };

        if let Some(pos) = existing_idx {
            if let Some(new_sig) = block.get("signature").and_then(|v| v.as_str()) {
                if let Some(obj) = dst[pos].as_object_mut() {
                    obj.insert("signature".to_string(), json!(new_sig));
                }
            }
            if block_type == "reasoning" || block_type == "thinking" {
                if let (Some(existing), Some(incoming)) =
                    (dst[pos].as_object_mut(), block.as_object())
                {
                    for (key, value) in incoming {
                        if key != "signature" && !value.is_null() {
                            existing.insert(key.clone(), value.clone());
                        }
                    }
                }
            }
        } else {
            dst.push(block);
        }
    }
}

#[derive(Default)]
struct ChoiceAccumulator {
    content: String,
    responses_streamed_text: String,
    /// Per-block content text for Anthropic interleaved output.
    /// Key is the content block index from the stream.
    content_per_block: HashMap<u64, String>,
    reasoning: String,
    /// Per-block reasoning text for Anthropic interleaved thinking.
    /// Key is the content block index from the stream.
    reasoning_per_block: HashMap<u64, String>,
    finalized_reasoning: Option<String>,
    finalized_reasoning_per_block: HashMap<u64, String>,
    reasoning_per_key: HashMap<String, String>,
    reasoning_key_finalized: HashMap<String, bool>,
    reasoning_key_order: Vec<String>,
    thinking_blocks: Vec<serde_json::Value>,
    tool_calls: ToolCallAccumulator,
    citations: Vec<serde_json::Value>,
    server_content_blocks: Vec<serde_json::Value>,
    extra: serde_json::Map<String, serde_json::Value>,
    finish_reason: Option<String>,
    usage: Option<ChatUsage>,
    pending_think_parse: String,
    inside_think_tag: bool,
    pending_function_calls_parse: String,
    inside_function_calls_tag: bool,
    function_calls_xml_raw: String,
}

fn strip_mcp_prefix_from_tool_call(tc: &mut serde_json::Value) {
    if let Some(func) = tc.get_mut("function") {
        if let Some(name) = func
            .get("name")
            .and_then(|n| n.as_str())
            .map(|s| s.to_string())
        {
            if let Some(stripped) = name.strip_prefix("mcp_") {
                func["name"] = serde_json::json!(stripped);
            }
        }
    }
}

pub(crate) const TRUNCATED_TOOL_ARGUMENTS_ERROR: &str = "Tool call arguments were cut off at the output token limit; nothing was executed. Retry with smaller calls (split large content).";
const TRUNCATED_TOOL_MARKER: &str = "_refact_output_limit_truncated";

pub(crate) fn truncated_tool_arguments(call: &crate::call_validation::ChatToolCall) -> bool {
    call.extra_content
        .as_ref()
        .and_then(|extra| extra.get(TRUNCATED_TOOL_MARKER))
        .and_then(serde_json::Value::as_bool)
        == Some(true)
}

pub(crate) fn normalize_tool_call_with_finish(
    tc: &serde_json::Value,
    finish_reason: Option<&str>,
) -> Option<crate::call_validation::ChatToolCall> {
    let mut call = normalize_tool_call(tc)?;
    if finish_reason.and_then(super::generation::normalize_stop_reason)
        == Some(super::generation::NormalizedStopReason::ProviderLengthStop)
    {
        let complete = match tc
            .get("function")
            .and_then(|function| function.get("arguments"))
        {
            Some(serde_json::Value::Object(_)) => true,
            Some(serde_json::Value::String(arguments)) => {
                serde_json::from_str::<serde_json::Value>(arguments)
                    .is_ok_and(|value| value.is_object())
            }
            _ => false,
        };
        if !complete {
            call.function.arguments = "{}".into();
            let mut extra = call
                .extra_content
                .take()
                .unwrap_or_else(|| serde_json::json!({}));
            if !extra.is_object() {
                extra = serde_json::json!({});
            }
            extra[TRUNCATED_TOOL_MARKER] = serde_json::json!(true);
            call.extra_content = Some(extra);
        }
    }
    Some(call)
}

pub fn normalize_tool_call(tc: &serde_json::Value) -> Option<crate::call_validation::ChatToolCall> {
    let function = tc.get("function")?;
    let name = function
        .get("name")
        .and_then(|n| n.as_str())
        .filter(|s| !s.is_empty())?;

    let id = tc
        .get("id")
        .and_then(|i| i.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            format!(
                "call_{}",
                uuid::Uuid::new_v4().to_string().replace("-", "")[..24].to_string()
            )
        });

    let arguments = match function.get("arguments") {
        Some(serde_json::Value::String(s)) if s.trim().starts_with('{') => s.clone(),
        Some(serde_json::Value::Object(_)) => {
            serde_json::to_string(&function["arguments"]).unwrap_or_else(|_| "{}".to_string())
        }
        _ => "{}".to_string(),
    };

    let tool_type = tc
        .get("type")
        .and_then(|t| t.as_str())
        .unwrap_or("function")
        .to_string();

    let index = tc.get("index").and_then(|i| i.as_u64()).map(|i| i as usize);

    let extra_content = tc.get("extra_content").filter(|v| !v.is_null()).cloned();

    Some(crate::call_validation::ChatToolCall {
        id,
        index,
        function: crate::call_validation::ChatToolFunction {
            name: name.to_string(),
            arguments,
        },
        tool_type,
        extra_content,
        started_at_ms: None,
        completed_at_ms: None,
    })
}

fn should_finish_on_anthropic_stop_reason_eof(
    wire_format: WireFormat,
    accumulators: &[ChoiceAccumulator],
) -> bool {
    wire_format == WireFormat::AnthropicMessages
        && accumulators.iter().any(|acc| {
            matches!(
                acc.finish_reason.as_deref(),
                Some("end_turn" | "stop_sequence")
            )
        })
}

async fn read_error_body_bounded(response: reqwest::Response) -> String {
    const ERROR_BODY_MAX_BYTES: usize = 64 * 1024;
    const ERROR_BODY_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
    let timeout = ERROR_BODY_READ_TIMEOUT;

    let mut stream = response.bytes_stream();
    let mut buffer: Vec<u8> = Vec::new();
    let mut truncated = false;

    let read_fut = async {
        while let Some(chunk_res) = stream.next().await {
            match chunk_res {
                Ok(chunk) => {
                    let remaining = ERROR_BODY_MAX_BYTES.saturating_sub(buffer.len());
                    if remaining == 0 {
                        truncated = true;
                        break;
                    }
                    if chunk.len() > remaining {
                        buffer.extend_from_slice(&chunk[..remaining]);
                        truncated = true;
                        break;
                    }
                    buffer.extend_from_slice(&chunk);
                }
                Err(_) => break,
            }
        }
    };

    let timed_out = tokio::time::timeout(timeout, read_fut).await.is_err();

    let mut text = String::from_utf8_lossy(&buffer).into_owned();
    if truncated {
        text.push_str(" [error body truncated]");
    }
    if timed_out {
        text.push_str(" [error body read timeout]");
    }
    text
}

fn parse_retry_after_ms(value: &str) -> Option<u64> {
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(seconds.saturating_mul(1000));
    }
    let date = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    Some(
        date.signed_duration_since(chrono::Utc::now())
            .num_milliseconds()
            .max(0) as u64,
    )
}

fn format_llm_error_body(status_label: &str, text: &str, secret: Option<&str>) -> String {
    let redacted = match secret.filter(|secret| !secret.is_empty()) {
        Some(secret) => text.replace(secret, "[REDACTED]"),
        None => text.to_string(),
    };
    let redacted = safe_provider_error_diagnostic(&redacted);
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&redacted) {
        if let Some(detail) = json.get("detail") {
            return format!("LLM error ({}): {}", status_label, detail);
        }
        if let Some(msg) = json.pointer("/error/message") {
            return format!("LLM error ({}): {}", status_label, msg);
        }
        if let Some(err_obj) = json.get("error") {
            return format!("LLM error ({}): {}", status_label, err_obj);
        }
    }
    let preview = safe_truncate(&redacted, 500);
    format!("LLM error ({}): {}", status_label, preview)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call_validation::ChatMessage;
    #[cfg(unix)]
    use refact_core::provider_types::{
        CredentialSpec, DEFAULT_CREDENTIAL_REFRESH_INTERVAL_MS, DEFAULT_CREDENTIAL_TIMEOUT_MS,
    };
    use refact_privacy::{PolicyLoad, PrivacyPolicy};
    use refact_privacy::{Zone};

    #[tokio::test]
    async fn opencode_go_headers_bind_to_conversation_and_provider_instance() {
        let url = "https://opencode.ai/inference/go/openai/v1/chat/completions";
        let mut model = model_record("opencode");
        model.endpoint = url.to_string();
        let app = app_with_privacy_policy(privacy_policy("opencode")).await;
        let params = StreamRunParams {
            llm_request: LlmRequest::new(
                model.id.clone(),
                vec![ChatMessage::new("user".into(), "hello".into())],
            ),
            model_rec: model.clone(),
            chat_id: Some("chat-one".into()),
            allow_websocket: false,
            abort_flag: None,
            abort_token: None,
            supports_tools: true,
            supports_reasoning: false,
            reasoning_type: None,
            supports_temperature: true,
            recovery_budget: None,
            goal_run: None,
        };
        let prepared = prepare_llm_stream_request(&app, &params, None, None)
            .await
            .unwrap()
            .unwrap();
        let headers = |model: &BaseModelRecord, chat_id, url: &str| {
            let mut parts = HttpParts {
                url: url.to_string(),
                headers: Default::default(),
                body: serde_json::json!({}),
            };
            apply_opencode_session_headers(model, chat_id, &mut parts);
            parts.headers
        };
        let first = &prepared.http_parts.headers;
        let session = &first["x-opencode-session"];
        assert_eq!(session.as_bytes().len(), 64);
        assert!(session.as_bytes().iter().all(u8::is_ascii_hexdigit));
        assert_eq!(
            first[reqwest::header::USER_AGENT],
            concat!("refact-lsp/", env!("CARGO_PKG_VERSION")),
        );
        assert_eq!(
            session,
            &headers(&model, Some("chat-one"), url)["x-opencode-session"]
        );
        assert_ne!(
            session,
            &headers(&model, Some("chat-two"), url)["x-opencode-session"]
        );
        let mut second = model_record("opencode_work");
        second.extra_headers.insert(
            crate::caps::caps::MODEL_BASE_PROVIDER_HEADER.into(),
            "opencode".into(),
        );
        assert_ne!(
            session,
            &headers(&second, Some("chat-one"), url)["x-opencode-session"]
        );
        for rejected in [
            "https://example.com/zen/go/v1/chat/completions",
            "https://opencode.ai/zen/v1/chat/completions",
            "https://opencode.ai/inference/openai/v1/chat/completions",
            "http://opencode.ai/zen/go/v1/chat/completions",
            "https://opencode.ai:8443/zen/go/v1/chat/completions",
        ] {
            assert!(headers(&model, Some("chat-one"), rejected).is_empty());
        }
        assert!(headers(&model_record("custom"), Some("chat-one"), url).is_empty());
        assert!(headers(&model, None, url).is_empty());
    }

    async fn tagged_stream_owner(
        app: &AppState,
        chat: &str,
        authority: Arc<crate::coordination::reconcile::GoalRunAuthority>,
    ) -> (
        Arc<tokio::sync::Mutex<ChatSession>>,
        Arc<super::super::generation::GoalStreamExecution>,
    ) {
        let mut live = ChatSession::new(chat.into());
        live.begin_execution_origin();
        live.start_stream().unwrap();
        let owner = Arc::new(tokio::sync::Mutex::new(live));
        let live = owner.lock().await;
        let execution = Arc::new(
            super::super::goal_execution::GoalExecution::capture(authority, &owner, &live).unwrap(),
        );
        let pin = super::super::generation::GoalStreamExecution::capture(execution, &live).unwrap();
        drop(live);
        app.chat
            .sessions
            .write()
            .await
            .insert(chat.into(), owner.clone());
        (owner, pin)
    }

    #[tokio::test]
    async fn durable_goal_provider_send_rechecks_stop_after_preparation() {
        use crate::coordination::{launch_intents::LaunchIntent, leases::LeaseManager};
        use refact_work_core::{CoordinationSettings, ProjectKey, WorkKey};
        use refact_work_core::store::CoordinationStore;
        use refact_work_core::store::records::now_ms;

        let workspace = tempfile::tempdir().unwrap();
        let db = workspace.path().join("work.sqlite");
        let settings = CoordinationSettings::default();
        let store = Arc::new(CoordinationStore::open(&db, &settings).await.unwrap());
        let peer = CoordinationStore::open(&db, &settings).await.unwrap();
        let project = ProjectKey::new("provider-goal-project");
        let access = store.authorize(project.clone());
        let peer_access = peer.authorize(project);
        let chat = "goal-provider-controller";
        let key = WorkKey::goal("goal-provider-work");
        let goal = store
            .import_goal_work(
                &access,
                &key,
                chat,
                json!({
                    "status": "active",
                    "source_paths": [workspace.path().join(".env-retained-goal")],
                }),
            )
            .await
            .unwrap();
        let leases =
            Arc::new(LeaseManager::new(store, access, "provider-engine", &settings).unwrap());
        let (mut intent, authority) =
            LaunchIntent::claim_for_goal(leases, key.run(1), goal.revision, chat)
                .await
                .unwrap();
        intent.dispatched(now_ms()).await.unwrap();
        intent.acknowledged(now_ms()).await.unwrap();
        authority.validate().await.unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (hits, server) = super::super::generation_retry_tests::serve_statuses(
            listener,
            vec![(200, None, "data: [DONE]\n\n"); 2],
        )
        .await;
        let server = tokio_util::task::AbortOnDropHandle::new(server);
        let app = app_with_privacy_policy(privacy_policy("goal-send-fixture")).await;
        let mut model = model_record("goal-send-fixture");
        model.endpoint = format!("http://{address}/v1/chat/completions");
        let mut params = controlled_params(&model, None, None);
        params.chat_id = Some(chat.into());
        let (owner, pin) = tagged_stream_owner(&app, chat, authority.clone()).await;
        params.goal_run = Some(pin);
        let prepare = || {
            prepare_owned_llm_stream_request(
                &app,
                &params,
                params.llm_request.clone(),
                false,
                None,
                Some(Arc::downgrade(&owner)),
                None,
                None,
            )
        };
        let mut replaced = prepare().await.unwrap().unwrap();
        let replacement = Arc::new(tokio::sync::Mutex::new(ChatSession::new(chat.into())));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat.into(), replacement);
        authority.validate().await.unwrap();
        let refused = send_http_stream_request(&app, &params, &mut replaced).await;
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "the detached owner sent a prompt"
        );
        assert_eq!(refused.err().unwrap().message, GOAL_RUN_SEND_REFUSED);
        app.chat
            .sessions
            .write()
            .await
            .insert(chat.into(), owner.clone());
        let mut history_params = params.clone();
        history_params.llm_request.append_only_history = true;
        {
            let mut live = owner.lock().await;
            let route = super::super::cache_diagnostics::sent_history_route(
                &model.id,
                &model.name,
                model.wire_format,
                &model.endpoint,
            );
            live.thread.sent_provider_history = Some(
                super::super::cache_diagnostics::check_sent_history(
                    route,
                    &json!({"messages": [{"role": "user", "content": "sent previously"}]}),
                    model.wire_format,
                )
                .unwrap(),
            );
            live.discard_draft_for_pause();
            let (replacement_draft, abort) = live.start_stream().unwrap();
            history_params.abort_flag = Some(abort);
            history_params.abort_token = Some(live.execution_cancellation.clone());
            assert!(!params.goal_run.as_ref().unwrap().matches(&live));
            assert_eq!(
                live.draft_message.as_ref().unwrap().message_id,
                replacement_draft
            );
        }
        let prepared = prepare_owned_llm_stream_request(
            &app,
            &history_params,
            history_params.llm_request.clone(),
            false,
            None,
            None,
            None,
            None,
        )
        .await;
        {
            let mut live = owner.lock().await;
            assert!(
                live.draft_message.is_some(),
                "stale history preparation discarded the replacement draft"
            );
            assert!(live.runtime.pause_reasons.is_empty());
            assert_eq!(prepared.err().unwrap().message, GOAL_RUN_SEND_REFUSED);
            live.thread.sent_provider_history = None;
            let execution = Arc::new(
                super::super::goal_execution::GoalExecution::capture(
                    authority.clone(),
                    &owner,
                    &live,
                )
                .unwrap(),
            );
            params.goal_run =
                super::super::generation::GoalStreamExecution::capture(execution, &live);
        }
        let mut current = prepare_owned_llm_stream_request(
            &app,
            &params,
            params.llm_request.clone(),
            false,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap()
        .unwrap();
        let prepare = || {
            prepare_owned_llm_stream_request(
                &app,
                &params,
                params.llm_request.clone(),
                false,
                None,
                None,
                None,
                None,
            )
        };
        let mut stale = prepare().await.unwrap().unwrap();
        let mut restricted = prepare().await.unwrap().unwrap();
        assert_eq!(
            send_http_stream_request(&app, &params, &mut current)
                .await
                .unwrap()
                .0
                .status(),
            200
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        app.gcx.privacy_policy_load.write().unwrap().policy =
            Arc::new(privacy_policy("different-provider"));
        crate::privacy::publish_test_filename_inputs(&app.gcx);
        authority.validate().await.unwrap();
        let refused = send_http_stream_request(&app, &params, &mut restricted).await;
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "retained text reached a restricted provider"
        );
        let error = refused
            .err()
            .expect("the retained source lost its privacy clearance");
        assert_eq!(error.message, GOAL_RUN_PRIVACY_REFUSED);
        assert!(!error.permits_automatic_retry());
        app.gcx.privacy_policy_load.write().unwrap().policy =
            Arc::new(privacy_policy("goal-send-fixture"));
        crate::privacy::publish_test_filename_inputs(&app.gcx);

        let ws_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_endpoint = format!("ws://{}/codex/responses", ws_listener.local_addr().unwrap());
        let mut ws_model = model_record("openai_codex");
        ws_model.endpoint = format!("http://{address}/chatgpt.com/backend-api/codex/responses");
        ws_model.wire_format = WireFormat::OpenaiResponses;
        ws_model.extra_headers.insert(
            crate::providers::openai_codex::CODEX_WEBSOCKET_ENDPOINT_HEADER.into(),
            ws_endpoint,
        );
        app.gcx.privacy_policy_load.write().unwrap().policy =
            Arc::new(privacy_policy("openai_codex"));
        crate::privacy::publish_test_filename_inputs(&app.gcx);
        let mut ws_params = controlled_params(&ws_model, None, None);
        ws_params.chat_id = params.chat_id.clone();
        ws_params.goal_run = params.goal_run.clone();
        ws_params.allow_websocket = true;
        let mut collector = ReplayCollector::default();
        let send_ws = run_llm_stream(app.clone(), ws_params, &mut collector);
        let stop_during_handshake = async {
            let (tcp, _) = ws_listener.accept().await.unwrap();
            let mut stopped = goal.state.clone();
            stopped["status"] = json!("stopped");
            peer.stop_goal_work_guarded(&peer_access, &key, goal.revision, chat, stopped, ())
                .await
                .unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            match socket.next().await {
                None | Some(Err(_)) => {}
                Some(Ok(frame)) => assert!(
                    frame.is_close(),
                    "revoked WebSocket sent a frame: {frame:?}"
                ),
            }
        };
        let (ws_result, ()) = tokio::time::timeout(CODEX_WS_TEST_TIMEOUT, async {
            tokio::join!(send_ws, stop_during_handshake)
        })
        .await
        .expect("dispatch and the loopback peer must finish");
        assert_eq!(
            ws_result
                .err()
                .expect("worker must refuse the prompt")
                .message,
            GOAL_RUN_SEND_REFUSED
        );

        let error = send_http_stream_request(&app, &params, &mut stale)
            .await
            .err()
            .expect("a request prepared before Stop must be refused at send");
        assert_eq!(error.message, GOAL_RUN_SEND_REFUSED);
        assert!(!error.permits_automatic_retry());
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "the revoked request sent a prompt"
        );
        server.abort();
        let _ = server.await;
        intent.terminal(now_ms()).await.unwrap();
    }

    #[tokio::test]
    async fn durable_goal_lost_provider_response_is_not_retried() {
        use crate::coordination::{launch_intents::LaunchIntent, leases::LeaseManager};
        use refact_work_core::{
            CoordinationSettings, CoordinationStore, IntentState, ProjectKey, WorkKey,
        };
        use refact_work_core::store::records::now_ms;

        let workspace = tempfile::tempdir().unwrap();
        let settings = CoordinationSettings::default();
        let store = Arc::new(CoordinationStore::open_in_memory(&settings).await.unwrap());
        let access = store.authorize(ProjectKey::new("goal-provider-loss"));
        let chat_id = "goal-provider-loss";
        let key = WorkKey::goal(chat_id);
        let goal = store
            .import_goal_work(
                &access,
                &key,
                chat_id,
                json!({
                    "source_paths": [workspace.path().join("goal.json")],
                }),
            )
            .await
            .unwrap();
        let leases = Arc::new(
            LeaseManager::new(store.clone(), access.clone(), "test-engine", &settings).unwrap(),
        );
        let (mut intent, authority) =
            LaunchIntent::claim_for_goal(leases, key.run(1), goal.revision, chat_id)
                .await
                .unwrap();
        intent.dispatched(now_ms()).await.unwrap();
        intent.acknowledged(now_ms()).await.unwrap();
        let app = app_with_privacy_policy(privacy_policy("goal-provider-loss")).await;
        let (_owner, pin) = tagged_stream_owner(&app, chat_id, authority).await;

        for tagged in [true, false] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let (hits, server) = super::super::generation_retry_tests::serve_statuses(
                listener,
                vec![(200, None, "")],
            )
            .await;
            let mut server = tokio_util::task::AbortOnDropHandle::new(server);
            let mut model = model_record("goal-provider-loss");
            model.endpoint = format!("http://{address}/v1/chat/completions");
            let mut params = controlled_params(&model, None, None);
            params.chat_id = Some(chat_id.into());
            params.goal_run = tagged.then(|| pin.clone());
            let result = tokio::time::timeout(
                Duration::from_secs(10),
                run_llm_stream(app.clone(), params, &mut ReplayCollector::default()),
            )
            .await
            .expect("a closed provider must settle the request");
            (&mut server).await.unwrap();
            assert_eq!(hits.load(Ordering::SeqCst), 1);
            let error = result
                .err()
                .expect("a response without completion cannot succeed");
            assert!(!error.partial_output_emitted);
            if tagged {
                assert_eq!(error.message, DELIVERY_UNKNOWN);
                assert!(!error.permits_automatic_retry());
            } else {
                assert!(
                    error
                        .message
                        .contains("ended unexpectedly without completion"),
                    "{error}"
                );
                assert!(error.permits_automatic_retry());
            }
        }
        let record = store
            .get_run_intent(&access, intent.run())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.state, IntentState::Acknowledged);
    }

    #[tokio::test]
    async fn codex_instruction_layout_survives_reload_tools_and_websocket() {
        use refact_chat_history::trajectory_snapshot::TrajectorySnapshot;
        use super::super::trajectories::{load_trajectory_for_chat, save_trajectory_snapshot};

        let app = app_with_privacy_policy(privacy_policy("openai_codex")).await;
        let workspace = tempfile::tempdir().unwrap();
        *app.gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().to_path_buf()];
        let mut model = model_record("openai_codex");
        model.endpoint = "https://chatgpt.com/backend-api/codex/responses".into();
        model.wire_format = WireFormat::OpenaiResponses;
        let params = controlled_params(&model, None, None);
        let prompt = ChatMessage::new("system".into(), "stable instruction".into());
        let first_user = ChatMessage::new("user".into(), "start".into());
        let assistant: ChatMessage = serde_json::from_value(json!({
            "role": "assistant", "content": "", "tool_calls": [{
                "id": "call_1", "type": "function", "function": {"name": "lookup", "arguments": "{}"}
            }]
        })).unwrap();
        let result: ChatMessage = serde_json::from_value(json!({
            "role":"tool", "content":"found", "tool_call_id":"call_1"
        }))
        .unwrap();
        let prepare = |live: Arc<tokio::sync::Mutex<ChatSession>>, messages: Vec<ChatMessage>| {
            let mut request = LlmRequest::new(model.id.clone(), messages);
            request.append_only_history = true;
            let audit = Arc::downgrade(&live);
            prepare_owned_llm_stream_request(
                &app,
                &params,
                request,
                false,
                None,
                Some(audit),
                None,
                None,
            )
        };
        let initial = vec![prompt.clone(), first_user];
        for legacy in [false, true] {
            let id = if legacy {
                "codex-layout-legacy"
            } else {
                "codex-layout-new"
            };
            let mut live = ChatSession::new(id.into());
            if legacy {
                let mut old_thread = serde_json::to_value(&live.thread).unwrap();
                old_thread
                    .as_object_mut()
                    .unwrap()
                    .remove("codex_developer_instructions");
                live.thread = serde_json::from_value(old_thread).unwrap();
            }
            let live = Arc::new(tokio::sync::Mutex::new(live));
            let first = prepare(live.clone(), initial.clone())
                .await
                .unwrap()
                .unwrap();
            let first_body = serde_json::from_slice::<Value>(&first.http_body).unwrap();
            assert_eq!(first_body, first.http_parts.body);
            if legacy {
                assert_eq!(first_body["instructions"], "stable instruction");
                assert_eq!(first_body["input"][0]["role"], "user");
            } else {
                assert_eq!(first_body["input"][0]["role"], "developer");
                assert_eq!(
                    first_body["input"][0]["content"][0]["text"],
                    "stable instruction"
                );
                assert_ne!(first_body["instructions"], "stable instruction");
            }
            REQUEST_FENCE
                .scope(first.fence, admit_model_send(None, None))
                .await
                .unwrap();
            let checkpoint = live.lock().await.thread.clone();
            assert!(checkpoint.sent_provider_history.is_some());
            save_trajectory_snapshot(
                app.gcx.clone(),
                TrajectorySnapshot::from_thread_parts(
                    id.into(),
                    &checkpoint,
                    initial.clone(),
                    "2026-05-29T00:00:00Z".into(),
                    1,
                ),
            )
            .await
            .unwrap();
            let loaded = load_trajectory_for_chat(app.gcx.clone(), id).await.unwrap();
            assert_eq!(loaded.thread.codex_developer_instructions, !legacy);
            assert_eq!(
                loaded.thread.sent_provider_history,
                checkpoint.sent_provider_history
            );
            let mut reloaded = ChatSession::new(id.into());
            reloaded.thread = loaded.thread;
            let live = Arc::new(tokio::sync::Mutex::new(reloaded));
            let next = prepare(
                live.clone(),
                [loaded.messages, vec![assistant.clone(), result.clone()]].concat(),
            )
            .await
            .unwrap()
            .unwrap();
            let second = &next.http_parts.body;
            let old_input = first_body["input"].as_array().unwrap();
            let new_input = second["input"].as_array().unwrap();
            assert_eq!(second["instructions"], first_body["instructions"]);
            assert!(new_input.starts_with(old_input));
            let full =
                prepare_openai_codex_websocket_body(second, &CodexWebSocketConnection::default());
            assert_eq!(full["input"], second["input"]);
            assert_eq!(full["instructions"], second["instructions"]);
            let mut connection = CodexWebSocketConnection::default();
            connection.last_request_body = Some(first_body.clone());
            connection.last_response = Some(
                super::super::openai_codex_ws::OpenAICodexWebSocketLastResponse {
                    response_id: "resp_1".into(),
                    output_items: vec![new_input[old_input.len()].clone()],
                },
            );
            let delta = prepare_openai_codex_websocket_body(second, &connection);
            assert_eq!(delta["previous_response_id"], "resp_1");
            assert_eq!(delta["input"], json!([new_input.last().unwrap()]));
            live.lock().await.thread.codex_developer_instructions = legacy;
            REQUEST_FENCE
                .scope(next.fence, admit_model_send(None, None))
                .await
                .unwrap();
            assert_eq!(
                live.lock().await.thread.codex_developer_instructions,
                legacy
            );
            if legacy {
                live.lock().await.replace_messages(initial.clone());
                let reset = prepare(live.clone(), initial.clone())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(reset.http_parts.body["input"][0]["role"], "developer");
                REQUEST_FENCE
                    .scope(reset.fence, admit_model_send(None, None))
                    .await
                    .unwrap();
            }
        }
    }

    #[tokio::test]
    #[ignore = "live Codex Luna comparison using preconfigured OAuth and synthetic messages"]
    async fn live_codex_instruction_luna() {
        use crate::providers::openai_codex::{OpenAICodexProvider, CODEX_WEBSOCKET_ENDPOINT_HEADER};
        use crate::providers::traits::ProviderTrait;
        use crate::providers::oauth_refresh::OAUTH_AUTH_EPOCH_HEADER;
        use std::fmt::Write;

        const ENDPOINT: &str = "https://chatgpt.com/backend-api/codex/responses";
        const WEBSOCKET: &str = "wss://chatgpt.com/backend-api/codex/responses";
        const PROMPT: &str = "This is a synthetic cache benchmark. Reply with exactly OK.";
        let home = std::env::var_os("HOME").expect("HOME required for the live test");
        let config = std::env::var_os("REFACT_DAEMON_CONFIG_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(home).join(".config/refact"));
        let config = crate::providers::config_store::provider_config_path(&config, "openai_codex");
        let bytes = std::fs::read(config).expect("read configured Codex provider");
        let yaml =
            serde_yaml::from_slice(&bytes).unwrap_or_else(|_| panic!("invalid provider YAML"));
        let mut provider = OpenAICodexProvider::default();
        assert!(provider.provider_settings_apply(yaml).is_ok());
        assert!(
            provider.oauth_tokens.has_valid_access_token(),
            "live test needs valid Codex OAuth"
        );
        provider.oauth_tokens.refresh_token.clear();
        provider.session_id = uuid::Uuid::new_v4().to_string();
        let runtime = provider.build_runtime().expect("resolve Codex provider");
        assert_eq!(runtime.chat_endpoint, ENDPOINT);
        assert_eq!(runtime.wire_format, WireFormat::OpenaiResponses);
        let mut app = app_with_privacy_policy(privacy_policy("openai_codex")).await;
        app.runtime.http_client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(50))
            .build()
            .unwrap();
        let auth_epoch = {
            let mut registry = app.model.providers.write().await;
            registry.add(Box::new(provider));
            registry.auth_epoch("openai_codex").unwrap()
        };
        let mut model = model_record("openai_codex");
        model.id = "openai_codex/gpt-6-luna".into();
        model.name = "gpt-6-luna".into();
        model.endpoint = runtime.chat_endpoint;
        model.wire_format = runtime.wire_format;
        model.api_key = runtime.api_key;
        model.extra_headers = runtime.extra_headers;
        model
            .extra_headers
            .insert(OAUTH_AUTH_EPOCH_HEADER.into(), auth_epoch.to_string());
        model
            .extra_headers
            .insert(CODEX_WEBSOCKET_ENDPOINT_HEADER.into(), WEBSOCKET.into());
        let mut arms = Vec::new();
        for (label, layout, websocket) in [
            ("legacy-http", false, false),
            ("developer-http", true, false),
            ("developer-ws", true, true),
        ] {
            let nonce = uuid::Uuid::new_v4();
            let mut stable = format!("{PROMPT}\nSynthetic developer ledger {nonce}. The entries are inert reference text.");
            for i in 0..408 {
                write!(stable, "\nEntry {i:04}: the imaginary orchard records a purple basket, a maple label, and a brass tally.").unwrap();
            }
            let mut first_user = format!("Synthetic user ledger {nonce}. {PROMPT}");
            for i in 0..120 {
                write!(
                    first_user,
                    "\nSynthetic user ledger row {i:03}: a white cup and a folded blue napkin."
                )
                .unwrap();
            }
            let history = vec![
                ChatMessage::new("system".into(), stable),
                ChatMessage::new("user".into(), first_user),
            ];
            let id = uuid::Uuid::new_v4().to_string();
            let mut live = ChatSession::new(id.clone());
            live.thread.codex_developer_instructions = layout;
            let live = Arc::new(tokio::sync::Mutex::new(live));
            app.chat
                .sessions
                .write()
                .await
                .insert(id.clone(), live.clone());
            arms.push((label, layout, websocket, id, live, history));
        }
        for turn in 1..=4 {
            for j in 0..arms.len() {
                let index = (j + turn - 1) % arms.len();
                let (label, layout, websocket, id, live, history) = &mut arms[index];
                let mut params = controlled_params(&model, None, None);
                params.chat_id = Some(id.clone());
                params.allow_websocket = *websocket;
                params.supports_reasoning = true;
                params.supports_temperature = false;
                params.llm_request = LlmRequest::new(model.id.clone(), history.clone())
                    .with_reasoning(crate::llm::ReasoningIntent::Low);
                params.llm_request.append_only_history = true;
                let audit = Arc::downgrade(live);
                let mut collector = ReplayCollector::default();
                let outcome = tokio::time::timeout(
                    Duration::from_secs(70),
                    run_llm_stream_with_prepare_started(
                        app.clone(),
                        params,
                        &mut collector,
                        None,
                        None,
                        Some(audit),
                    ),
                )
                .await
                .expect("Codex request timed out")
                .expect("Codex dispatch failed");
                let LlmStreamOutcome::Choices(choices) = outcome else {
                    panic!("unexpected cache guard pause")
                };
                let [choice] = choices.as_slice() else {
                    panic!("expected one response")
                };
                assert_eq!(choice.content.trim(), "OK");
                assert!(choice.tool_calls_raw.is_empty());
                let usage = choice.usage.as_ref().expect("missing Luna usage");
                let cached = usage.cache_read_tokens.unwrap_or(0);
                let input = usage.prompt_tokens + usage.cache_creation_tokens.unwrap_or(0) + cached;
                let checkpoint = live
                    .lock()
                    .await
                    .thread
                    .sent_provider_history
                    .clone()
                    .unwrap();
                assert_eq!(checkpoint.len, (turn - 1) * 2 + 1 + usize::from(*layout));
                println!(
                    "LUNA arm={label} turn={turn} input={input} cached={cached} output={}",
                    usage.completion_tokens
                );
                history.push(ChatMessage::new("assistant".into(), "OK".into()));
                history.push(ChatMessage::new(
                    "user".into(),
                    format!("Synthetic follow-up {turn}. {PROMPT}"),
                ));
            }
        }
        for (_, _, _, _, live, _) in arms {
            live.lock().await.openai_codex_websocket = Default::default();
        }
    }

    async fn cache_guard_wire_fixture(
        wire: WireFormat,
    ) -> (
        AppState,
        StreamRunParams,
        Arc<tokio::sync::Mutex<ChatSession>>,
    ) {
        let app = app_with_privacy_policy(privacy_policy("cache-guard")).await;
        let mut model = model_record("cache-guard");
        model.wire_format = wire;
        model.supports_cache_control = true;
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.chat_models.insert(
            model.id.clone(),
            Arc::new(crate::caps::ChatModelRecord {
                base: model.clone(),
                ..Default::default()
            }),
        );
        crate::global_context::tests::install_stamped_caps(
            &app.gcx,
            Arc::new(caps),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_secs(),
        )
        .await;
        let mut live = ChatSession::new("guard-wire".into());
        let (_, flag) = live.start_stream().unwrap();
        let mut params = controlled_params(
            &model,
            None,
            Some((flag, live.execution_cancellation.clone())),
        );
        params.chat_id = Some(live.chat_id.clone());
        params.llm_request.append_only_history = true;
        params.llm_request.cache_control = crate::llm::CacheControl::Ephemeral;
        live.cache_guard_snapshot =
            Some(json!({"messages":[{"role":"user","content":"previous"}]}));
        let session = Arc::new(tokio::sync::Mutex::new(live));
        app.chat
            .sessions
            .write()
            .await
            .insert("guard-wire".into(), session.clone());
        (app, params, session)
    }

    #[tokio::test]
    async fn cache_guard_only_pauses_the_marked_anthropic_wire() {
        for wire in [
            WireFormat::AnthropicMessages,
            WireFormat::OpenaiChatCompletions,
        ] {
            let (app, params, owner) = cache_guard_wire_fixture(wire).await;
            let prepared = prepare_owned_llm_stream_request(
                &app,
                &params,
                params.llm_request.clone(),
                false,
                None,
                Some(Arc::downgrade(&owner)),
                None,
                None,
            )
            .await
            .unwrap();
            let live = owner.lock().await;
            if wire == WireFormat::AnthropicMessages {
                assert!(prepared.is_none());
                assert_eq!(live.runtime.pause_reasons.len(), 1);
                assert!(live.draft_message.is_none());
            } else {
                let prepared = prepared.expect("OpenAI markers must not cause a cache pause");
                assert_eq!(
                    prepared.http_parts.body["messages"][0]["content"][0]["cache_control"]["type"],
                    "ephemeral"
                );
                assert!(prepared.snapshot_for_commit.is_none());
                assert!(live.runtime.pause_reasons.is_empty());
                assert!(live.draft_message.is_some());
            }
        }
    }

    #[tokio::test]
    async fn cache_guard_cannot_pause_a_replaced_owner_or_draft() {
        for change in ["owner", "draft", "execution", "cancelled"] {
            let (app, params, owner) =
                cache_guard_wire_fixture(WireFormat::AnthropicMessages).await;
            let (entered, mut entry) = tokio::sync::mpsc::unbounded_channel();
            let release = tokio_util::sync::CancellationToken::new();
            let _release_on_failure = release.clone().drop_guard();
            let prepare = WIRE_PREPARATION_GATE.scope(
                (entered, release.clone()),
                prepare_owned_llm_stream_request(
                    &app,
                    &params,
                    params.llm_request.clone(),
                    false,
                    None,
                    Some(Arc::downgrade(&owner)),
                    None,
                    None,
                ),
            );
            tokio::pin!(prepare);
            tokio::select! {
                _ = &mut prepare => panic!("request did not wait at wire preparation"),
                hit = tokio::time::timeout(Duration::from_secs(10), entry.recv()) => assert_eq!(hit.unwrap(), Some(())),
            }
            let current = if change == "owner" {
                let mut replacement = ChatSession::new("guard-wire".into());
                replacement.start_stream().unwrap();
                replacement.cache_guard_snapshot = owner.lock().await.cache_guard_snapshot.clone();
                let current = Arc::new(tokio::sync::Mutex::new(replacement));
                app.chat
                    .sessions
                    .write()
                    .await
                    .insert("guard-wire".into(), current.clone());
                current
            } else {
                let mut live = owner.lock().await;
                if change == "draft" {
                    live.discard_draft_for_pause();
                    live.start_stream().unwrap();
                } else if change == "cancelled" {
                    live.cancel_execution();
                } else {
                    live.begin_execution_origin();
                }
                owner.clone()
            };
            let draft = current
                .lock()
                .await
                .draft_message
                .as_ref()
                .unwrap()
                .message_id
                .clone();
            release.cancel();
            let outcome = tokio::time::timeout(Duration::from_secs(10), &mut prepare)
                .await
                .unwrap();
            let live = current.lock().await;
            assert!(
                live.runtime.pause_reasons.is_empty(),
                "paused replacement {change}"
            );
            assert!(!live.abort_flag.load(Ordering::Acquire));
            assert_eq!(live.draft_message.as_ref().unwrap().message_id, draft);
            assert_eq!(
                outcome
                    .err()
                    .expect("stale request must not dispatch")
                    .message,
                ABORT_ERROR_MESSAGE
            );
        }
    }

    #[tokio::test]
    async fn sent_history_admission_records_each_wire_request_despite_changed_live_checkpoint() {
        let app = app_with_privacy_policy(privacy_policy("history-fixture")).await;
        let model = model_record("history-fixture");
        let params = controlled_params(&model, None, None);
        let session = Arc::new(tokio::sync::Mutex::new(ChatSession::new(
            "history-fixture".into(),
        )));
        let audit = Arc::downgrade(&session);
        let prepare = |contents: &[&str]| {
            let mut request = LlmRequest::new(
                model.id.clone(),
                contents
                    .iter()
                    .map(|s| ChatMessage::new("user".into(), (*s).into()))
                    .collect(),
            );
            request.append_only_history = true;
            prepare_owned_llm_stream_request(
                &app,
                &params,
                request,
                false,
                None,
                Some(audit.clone()),
                None,
                None,
            )
        };
        let initial = prepare(&["sent"]).await.unwrap().unwrap();
        let appended = prepare(&["sent", "appended"]).await.unwrap().unwrap();
        let mutated = prepare(&["changed", "appended"]).await.unwrap().unwrap();
        assert!(session.lock().await.thread.sent_provider_history.is_none());

        REQUEST_FENCE
            .scope(initial.fence.clone(), admit_model_send(None, None))
            .await
            .unwrap();
        {
            let mut live = session.lock().await;
            let checkpoint = live.thread.sent_provider_history.take().unwrap();
            assert_eq!(checkpoint.len, 1);
            let saved = serde_json::to_vec(&checkpoint).unwrap();
            live.thread.sent_provider_history = Some(serde_json::from_slice(&saved).unwrap());
        }
        REQUEST_FENCE
            .scope(appended.fence, admit_model_send(None, None))
            .await
            .unwrap();
        let admitted = session
            .lock()
            .await
            .thread
            .sent_provider_history
            .clone()
            .unwrap();
        assert_eq!(admitted.len, 2);

        // A legacy or damaged digest is not authorization to refuse a new request.
        let mut legacy = admitted.clone();
        legacy.digest = "unknown digest format".into();
        legacy.image_projection_start = Some(legacy.len + 1);
        session.lock().await.thread.sent_provider_history = Some(legacy);
        let next = prepare(&["fresh"]).await.unwrap().unwrap();
        for prepared in [next, initial, mutated] {
            let expected = prepared
                .fence
                .as_ref()
                .unwrap()
                .sent_history
                .as_ref()
                .unwrap()
                .candidate()
                .clone();
            assert_eq!(expected.image_projection_start, None);
            REQUEST_FENCE
                .scope(prepared.fence, admit_model_send(None, None))
                .await
                .unwrap();
            assert_eq!(
                session.lock().await.thread.sent_provider_history.as_ref(),
                Some(&expected)
            );
        }
    }

    #[tokio::test]
    async fn reloaded_history_dispatches_changed_tools_and_planner_arguments_once_to_provider() {
        use crate::chat::trajectories::{load_trajectory_for_chat, save_trajectory_snapshot};
        use refact_chat_api::SessionState;
        use refact_chat_history::trajectory_snapshot::TrajectorySnapshot;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let id = "history-dispatch-fixture";
        let app = app_with_privacy_policy(privacy_policy(id)).await;
        let workspace = tempfile::tempdir().unwrap();
        *app.gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().to_path_buf()];
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut model = model_record(id);
        model.endpoint = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let (sender, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            for request_count in 1.. {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut chunk = [0; 4096];
                let payload = loop {
                    let n = socket.read(&mut chunk).await.unwrap();
                    assert_ne!(n, 0);
                    request.extend_from_slice(&chunk[..n]);
                    if let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&request[..end]);
                        let length = headers
                            .lines()
                            .find_map(|line| {
                                let (key, value) = line.split_once(':')?;
                                key.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap();
                        if request.len() >= end + 4 + length {
                            let body = serde_json::from_slice::<Value>(
                                &request[end + 4..end + 4 + length],
                            )
                            .unwrap();
                            break body;
                        }
                    }
                };
                let (status, mime, body) = if request_count == 1 {
                    ("200 OK", "text/event-stream", "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
                } else {
                    (
                        "400 Bad Request",
                        "application/json",
                        r#"{"error":{"message":"provider rejected revised arguments"}}"#,
                    )
                };
                sender.send(payload).unwrap();
                let response = format!("HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        }));
        let saved_messages: Vec<ChatMessage> = serde_json::from_value(json!([
            {"role":"user", "content":"original user message"},
            {"role":"assistant", "content":"", "tool_calls":[{"id":"call_1", "type":"function", "function":{"name":"lookup", "arguments":"{}"}}]},
            {"role":"tool", "tool_call_id":"call_1", "content":"found"}
        ])).unwrap();
        let mut saved = ChatSession::new(id.into());
        let route = super::super::cache_diagnostics::sent_history_route(
            &model.id,
            &model.name,
            model.wire_format,
            &model.endpoint,
        );
        let old = super::super::cache_diagnostics::check_sent_history(
            route,
            &json!({"messages": [{"role": "user", "content": "original user message"}],
                "tools": [{"type": "function", "function": {"name": "retired_tool"}}]}),
            model.wire_format,
        )
        .unwrap();
        saved.thread.sent_provider_history = Some(old.clone());
        save_trajectory_snapshot(
            app.gcx.clone(),
            TrajectorySnapshot::from_thread_parts(
                id.into(),
                &saved.thread,
                saved_messages,
                "2026-05-29T00:00:00Z".into(),
                1,
            ),
        )
        .await
        .unwrap();
        let loaded = load_trajectory_for_chat(app.gcx.clone(), id).await.unwrap();
        assert_eq!(loaded.thread.sent_provider_history.as_ref(), Some(&old));
        let session = Arc::new(tokio::sync::Mutex::new(ChatSession::new_with_trajectory(
            id.into(),
            loaded.messages,
            loaded.thread,
            "2026-05-29T00:00:00Z".into(),
            None,
            Vec::new(),
            None,
        )));
        session
            .lock()
            .await
            .add_message(ChatMessage::new("user".into(), "please reply".into()));
        app.chat
            .sessions
            .write()
            .await
            .insert(id.into(), session.clone());
        let reply = |arguments: &'static str| {
            let (app, model, session) = (app.clone(), model.clone(), session.clone());
            async move {
                let (flag, mut messages) = {
                    let mut live = session.lock().await;
                    let (_, flag) = live.start_stream().unwrap();
                    (flag, live.messages.clone())
                };
                let token = tokio_util::sync::CancellationToken::new();
                let mut params = controlled_params(&model, None, Some((flag, token)));
                params.chat_id = Some(id.into());
                params.supports_tools = true;
                messages[1].tool_calls.as_mut().unwrap()[0]
                    .function
                    .arguments = arguments.into();
                params.llm_request = LlmRequest::new(model.id.clone(), messages).with_tools(
                    vec![json!({"type":"function", "function":{"name":"lookup", "parameters":{"type":"object"}}})],
                    None,
                );
                params.llm_request.append_only_history = true;
                let audit = Arc::downgrade(&session);
                tokio::time::timeout(
                    Duration::from_secs(5),
                    run_llm_stream_with_prepare_started(
                        app,
                        params,
                        &mut ReplayCollector::default(),
                        None,
                        None,
                        Some(audit),
                    ),
                )
                .await
                .unwrap()
            }
        };
        let before = serde_json::to_value(&session.lock().await.messages).unwrap();
        let LlmStreamOutcome::Choices(choices) = reply("{}").await.unwrap() else {
            panic!("a tool schema change must reach the provider");
        };
        assert_eq!(choices[0].content, "ok");
        let first = requests.try_recv().unwrap();
        assert_eq!(first["tools"][0]["function"]["name"], "lookup");
        assert_eq!(
            first["messages"][1]["tool_calls"][0]["function"]["arguments"],
            "{}"
        );
        assert!(requests.is_empty());
        let sent = {
            let mut live = session.lock().await;
            assert!(live.runtime.pause_reasons.is_empty());
            assert_eq!(serde_json::to_value(&live.messages).unwrap(), before);
            let sent = live.thread.sent_provider_history.clone().unwrap();
            assert_eq!(sent.route, old.route);
            assert_ne!(sent.digest, old.digest);
            live.discard_draft_for_pause();
            live.set_runtime_state(SessionState::Idle, None);
            live.thread.task_meta = Some(crate::chat::types::TaskMeta {
                task_id: "history-task".into(),
                role: "planner".into(),
                agent_id: None,
                card_id: None,
                planner_chat_id: None,
            });
            sent
        };
        let revised = r#"{"query":"changed"}"#;
        let error = reply(revised).await.err().expect("provider rejection");
        assert!(error.message.contains("400"), "{error}");
        assert!(
            error
                .message
                .contains("provider rejected revised arguments"),
            "{error}"
        );
        assert!(!error.should_retry(0, &AtomicBool::new(false)));
        let second = requests.try_recv().unwrap();
        assert_eq!(second["tools"], first["tools"]);
        assert_eq!(
            second["messages"][1]["tool_calls"][0]["function"]["arguments"],
            revised
        );
        assert!(requests.is_empty(), "a provider rejection was retried");
        let live = session.lock().await;
        assert!(live.runtime.pause_reasons.is_empty());
        assert_eq!(serde_json::to_value(&live.messages).unwrap(), before);
        assert_ne!(
            live.thread.sent_provider_history.as_ref().unwrap().digest,
            sent.digest
        );
    }

    #[tokio::test]
    async fn oauth_registry_validation_precedes_wire_preparation() {
        let app = app_with_privacy_policy(privacy_policy("openai_codex")).await;
        let mut model = model_record("openai_codex");
        model.extra_headers.insert(
            crate::providers::oauth_refresh::OAUTH_AUTH_EPOCH_HEADER.into(),
            "0".into(),
        );
        let _refreshing_registry = app.model.providers.write().await;
        let params = controlled_params(&model, None, None);
        let (entered, mut entry) = tokio::sync::mpsc::unbounded_channel();
        let release = tokio_util::sync::CancellationToken::new();
        let _release_on_failure = release.clone().drop_guard();
        let mut collector = ReplayCollector::default();
        let send = WIRE_PREPARATION_GATE.scope(
            (entered, release.clone()),
            run_llm_stream(app.clone(), params, &mut collector),
        );
        let error = tokio::time::timeout(std::time::Duration::from_secs(10), send)
            .await
            .expect("OAuth validation must finish without registry refresh or wire preparation")
            .err()
            .unwrap();
        assert_eq!(
            error.message,
            "OAuth credentials for provider 'openai_codex' changed or are unavailable"
        );
        assert!(entry.try_recv().is_err());
    }

    type HeldSend = (
        tokio::task::JoinHandle<Result<LlmStreamOutcome, LlmStreamError>>,
        tokio::sync::mpsc::UnboundedReceiver<()>,
        tokio_util::sync::CancellationToken,
        tokio::sync::mpsc::UnboundedReceiver<HeldHttpAttempt>,
    );

    /// Starts a send that stops inside wire preparation until `release` is cancelled.
    fn held_send(
        app: &AppState,
        model: &BaseModelRecord,
        pin: Option<PublishedProvider>,
    ) -> HeldSend {
        let (entered, entry) = tokio::sync::mpsc::unbounded_channel();
        let release = tokio_util::sync::CancellationToken::new();
        let (hook, attempts) = tokio::sync::mpsc::unbounded_channel();
        let app = app.clone();
        let params = controlled_params(model, None, None);
        let gate = (entered, release.clone());
        let send = tokio::spawn(HTTP_ATTEMPT_HOOK.scope(
            hook,
            WIRE_PREPARATION_GATE.scope(
                gate,
                with_published_provider(pin, async move {
                    run_llm_stream(app, params, &mut ReplayCollector::default()).await
                }),
            ),
        ));
        (send, entry, release, attempts)
    }

    /// Waits for a held send that must be refused before it reaches the provider.
    async fn assert_refused(
        send: tokio::task::JoinHandle<Result<LlmStreamOutcome, LlmStreamError>>,
        attempts: &mut tokio::sync::mpsc::UnboundedReceiver<HeldHttpAttempt>,
    ) -> LlmStreamError {
        tokio::select! {
            biased;
            outcome = send => outcome.unwrap().err().expect("the send must be refused"),
            Some((_, respond)) = attempts.recv() => {
                let _ = respond.send(provider_attempt_response(reqwest::StatusCode::BAD_REQUEST));
                panic!("a refused send reached the provider");
            }
        }
    }

    fn custom_provider_yaml(enabled: &str, models: &[(&str, u32)]) -> String {
        let models = models
            .iter()
            .map(|(model, n_ctx)| format!("  {model}: {{n_ctx: {n_ctx}}}\n"))
            .collect::<String>();
        format!(
            "enabled: true\nchat_endpoint: https://provider.invalid/v1/chat/completions\n\
             api_key: fixture-key\nenabled_models: [{enabled}]\ncustom_models:\n{models}"
        )
    }

    async fn custom_provider_app(yaml: &str) -> AppState {
        let app = app_with_privacy_policy(privacy_policy("custom")).await;
        let providers = app.gcx.config_dir.join("providers.d");
        std::fs::create_dir_all(&providers).unwrap();
        std::fs::write(providers.join("custom.yaml"), yaml).unwrap();
        crate::providers::http::ensure_provider_for_model_management(app.gcx.clone(), "custom")
            .await
            .unwrap();
        crate::global_context::refresh_caps_if_needed(&app.gcx, 0)
            .await
            .unwrap();
        app
    }

    #[tokio::test]
    async fn a_deselected_model_stays_refused_after_later_provider_edits() {
        for single_disk_edit in [false, true] {
            let models = [("model", 8192), ("other", 8192)];
            let app = custom_provider_app(&custom_provider_yaml("model, other", &models)).await;
            let published = app.gcx.published_chat_caps.load_full().unwrap();
            let model = published.caps.chat_models["custom/model"].base.clone();
            let (send, mut entry, release, mut attempts) = held_send(&app, &model, None);
            let _release_on_failure = release.clone().drop_guard();
            entry
                .recv()
                .await
                .expect("the send must reach wire preparation");
            if single_disk_edit {
                // One edit deselects the model and reconfigures another one.
                let mut edited = crate::providers::create_provider("custom").unwrap();
                let yaml = custom_provider_yaml("other", &[("model", 8192), ("other", 4096)]);
                edited
                    .provider_settings_apply(serde_yaml::from_str(&yaml).unwrap())
                    .unwrap();
                app.gcx.providers.write().await.add(edited);
            } else {
                crate::providers::http::set_provider_model_enabled(
                    app.gcx.clone(),
                    "custom",
                    "model",
                    false,
                )
                .await
                .unwrap();
                let mut registry = app.gcx.providers.write().await;
                let mut edit = registry.get_mut("custom").unwrap();
                edit.add_custom_model("unrelated".into(), Default::default());
            }
            release.cancel();
            assert_refused(send, &mut attempts).await;
            assert!(
                attempts.recv().await.is_none(),
                "a deselected model reached the provider"
            );
        }
    }

    #[tokio::test]
    async fn a_direct_record_is_refused_once_its_model_leaves_the_publication() {
        use crate::client_state::refresh::tests::republish_local_caps;
        let models = [("model", 8192), ("other", 8192)];
        let app = custom_provider_app(&custom_provider_yaml("model, other", &models)).await;
        let published = app.gcx.published_chat_caps.load_full().unwrap();
        // A subchat prepared its request from this publication.
        let model = published.caps.chat_models["custom/model"].base.clone();
        crate::providers::http::set_provider_model_enabled(
            app.gcx.clone(),
            "custom",
            "model",
            false,
        )
        .await
        .unwrap();
        assert!(republish_local_caps(&app.gcx).await);
        let republished = app.gcx.published_chat_caps.load_full().unwrap();
        assert!(!republished.caps.chat_models.contains_key("custom/model"));
        assert_eq!(
            republished.provider_revisions.get("custom"),
            published.provider_revisions.get("custom"),
            "a selection edit keeps the instance caps revision",
        );
        let (hook, mut attempts) = tokio::sync::mpsc::unbounded_channel();
        let send = tokio::spawn({
            let app = app.clone();
            HTTP_ATTEMPT_HOOK.scope(hook, async move {
                let params = controlled_params(&model, None, None);
                run_llm_stream(app, params, &mut ReplayCollector::default()).await
            })
        });
        assert_eq!(
            assert_refused(send, &mut attempts).await.message,
            MODEL_GONE
        );
        assert!(
            attempts.recv().await.is_none(),
            "a deselected model reached the provider"
        );
    }

    #[tokio::test]
    async fn removing_a_provider_specific_alias_refuses_its_prepared_send_and_new_selection() {
        use crate::providers::traits::ProviderTrait;
        let catalog = refact_core::models_dev::models_dev_snapshot_catalog()
            .as_ref()
            .unwrap();
        let (key, listed) = refact_providers::models_dev_provider::resolve_models_dev_provider(
            catalog,
            "moonshotai",
        )
        .expect("models.dev lists Moonshot");
        let (model_key, kimi) = listed.models.iter().next().expect("Moonshot lists a model");
        let families: Vec<(Box<dyn ProviderTrait>, String, String)> = vec![
            (
                Box::new(crate::providers::xai_oauth::XAIOAuthProvider::default()),
                "grok-4".into(),
                "xai/grok-4".into(),
            ),
            (
                Box::new(crate::providers::google_gemini::GoogleGeminiProvider::default()),
                "gemini-2.5-pro".into(),
                "google/gemini-2.5-pro".into(),
            ),
            (
                Box::new(crate::providers::claude_code::ClaudeCodeProvider::default()),
                "claude-opus-4-5-20251101".into(),
                "claude-opus-4-5".into(),
            ),
            (
                Box::new(crate::providers::kimi::KimiProvider::default()),
                kimi.id.trim().to_owned(),
                format!("{key}/{model_key}"),
            ),
        ];
        for (mut provider, model, alias) in families {
            let instance = provider.name().to_owned();
            let model_id = format!("{instance}/{model}");
            let app = app_with_privacy_policy(privacy_policy(&instance)).await;
            provider.set_model_enabled(&alias, true);
            app.gcx.providers.write().await.add(provider);
            let mut record = model_record(&instance);
            record.id = model_id.clone();
            record.name = model.clone();
            record.provider_caps_revision = app
                .gcx
                .providers
                .read()
                .await
                .instance_caps_revision(&instance);
            let mut caps = crate::caps::CodeAssistantCaps::default();
            let published_record = crate::caps::ChatModelRecord {
                base: record.clone(),
                ..Default::default()
            };
            caps.chat_models
                .insert(model_id.clone(), Arc::new(published_record));
            crate::global_context::tests::install_stamped_caps(&app.gcx, Arc::new(caps), 0).await;
            let published = app.gcx.published_chat_caps.load_full().unwrap();
            let pin = PublishedProvider::published(&model_id, &published);
            pin.verify_published(&app.gcx.provider_dispatch_authority)
                .unwrap();

            let (send, mut entry, release, mut attempts) =
                held_send(&app, &record, Some(pin.clone()));
            let _release_on_failure = release.clone().drop_guard();
            entry
                .recv()
                .await
                .expect("the send must reach wire preparation");
            app.gcx
                .providers
                .write()
                .await
                .get_mut_for_model_selection(&instance)
                .unwrap()
                .set_model_enabled(&alias, false);
            release.cancel();
            let refused = assert_refused(send, &mut attempts).await;
            assert_eq!(refused.message, PROVIDER_CHANGED, "{alias}");
            assert!(
                attempts.recv().await.is_none(),
                "{alias}: the model reached the provider"
            );
            // A new chat pins the selected model the same way, so it cannot select it.
            let snapshot = app.gcx.provider_dispatch_authority.snapshot();
            assert!(
                !PublishedProvider::published(&model_id, &published).matches(&snapshot),
                "{alias}"
            );
            drop(snapshot);
            assert!(
                !committed_model_available(&app.gcx, &published, &record),
                "{alias}"
            );
        }
    }

    #[tokio::test]
    async fn an_account_switch_never_sends_the_previous_accounts_discovered_model() {
        use crate::client_state::refresh::tests as refresh;
        use crate::providers::google_antigravity::GoogleAntigravityProvider;
        use crate::providers::openai_codex::OpenAICodexProvider;
        for codex in [true, false] {
            let instance = if codex {
                "openai_codex"
            } else {
                "google_antigravity"
            };
            let account = |name: &str| -> Box<dyn crate::providers::traits::ProviderTrait> {
                if codex {
                    let mut provider = OpenAICodexProvider::default();
                    // Settings other than the login stay as saved.
                    provider.session_id = "codex-session".into();
                    provider.enabled_models.push("discovered".into());
                    provider.oauth_tokens.access_token = format!("access-{name}");
                    provider.oauth_tokens.refresh_token = format!("refresh-{name}");
                    provider.oauth_tokens.expires_at = i64::MAX;
                    provider.oauth_tokens.chatgpt_account_id = format!("account-{name}");
                    Box::new(provider)
                } else {
                    let mut provider = GoogleAntigravityProvider::default();
                    provider.enabled = true;
                    provider.enabled_models.push("discovered".into());
                    provider.oauth_tokens.access_token = format!("access-{name}");
                    provider.oauth_tokens.refresh_token = format!("refresh-{name}");
                    provider.oauth_tokens.expires_at = i64::MAX;
                    provider.oauth_tokens.project_id = format!("project-{name}");
                    Box::new(provider)
                }
            };
            let app = app_with_privacy_policy(privacy_policy(instance)).await;
            app.gcx.providers.write().await.add(account("a"));
            // Account A's discovery lists a model the provider's local listing does not.
            let model = refresh::discovered_model("discovered");
            let discovered = refresh::discovered_caps(&app.gcx, instance, vec![model]).await;
            refresh::remember_test_discovery(&app.gcx, discovered).await;
            assert!(refresh::republish_local_caps(&app.gcx).await);
            let model_id = format!("{instance}/discovered");
            let published = app.gcx.published_chat_caps.load_full().unwrap();
            assert!(
                published.caps.chat_models.contains_key(&model_id),
                "{instance}: reused"
            );
            let account_a_record = published.caps.chat_models[&model_id].base.clone();

            // The login switches to account B; local caps republish; a new turn starts.
            app.gcx.providers.write().await.add(account("b"));
            assert!(refresh::republish_local_caps(&app.gcx).await);
            let published = app.gcx.published_chat_caps.load_full().unwrap();
            let Some(record) = published.caps.chat_models.get(&model_id) else {
                assert!(
                    !committed_model_available(&app.gcx, &published, &account_a_record),
                    "{instance}"
                );
                continue;
            };
            let model = record.base.clone();
            let (hook, mut attempts) = tokio::sync::mpsc::unbounded_channel();
            let send = tokio::spawn({
                let app = app.clone();
                HTTP_ATTEMPT_HOOK.scope(hook, async move {
                    let params = controlled_params(&model, None, None);
                    run_llm_stream(app, params, &mut ReplayCollector::default()).await
                })
            });
            if let Some((request, respond)) = attempts.recv().await {
                let body = request
                    .body()
                    .and_then(reqwest::Body::as_bytes)
                    .unwrap_or_default();
                let sent = format!("{:?} {}", request.headers(), String::from_utf8_lossy(body));
                assert!(
                    !sent.contains("account-a") && !sent.contains("project-a"),
                    "{instance}: account A's selector went out with account B's bearer: {sent}",
                );
                assert_eq!(
                    request.headers()[reqwest::header::AUTHORIZATION],
                    "Bearer access-b"
                );
                let _ = respond.send(provider_attempt_response(reqwest::StatusCode::BAD_REQUEST));
            }
            let _ = send.await;
        }
    }

    /// A request fence as dispatch builds it for `model_id` under the committed state.
    pub(super) fn committed_fence(
        app: &AppState,
        model_id: &str,
        pin: Option<PublishedProvider>,
    ) -> RequestFence {
        let instance = model_id.split('/').next().unwrap_or_default();
        let authority = app.gcx.provider_dispatch_authority.clone();
        let provider_revision = authority.snapshot().instance(instance).caps_revision;
        RequestFence {
            app: app.clone(),
            authority,
            provider_instance: instance.to_owned(),
            provider_revision,
            published_provider: pin,
            reconstruction_selected: None,
            oauth_epoch: None,
            oauth: None,
            filename: None,
            isolated_secondary: false,
            history_session: None,
            runner_history: None,
            sent_history: None,
            goal_run: None,
            governance: None,
        }
    }

    #[tokio::test]
    async fn a_pinned_oauth_receipt_survives_other_models_edits_but_not_its_own() {
        use crate::providers::xai_oauth::XAIOAuthProvider;
        let app = app_with_privacy_policy(privacy_policy("xai_oauth")).await;
        let mut provider = XAIOAuthProvider::default();
        provider.enabled = true;
        provider.oauth_tokens.access_token = "prepared-access".into();
        provider.oauth_tokens.expires_at = i64::MAX;
        provider.enabled_models = vec!["model".into(), "other".into()];
        let (epoch, caps_revision) = {
            let mut registry = app.gcx.providers.write().await;
            registry.add(Box::new(provider));
            (
                registry.auth_epoch("xai_oauth").unwrap(),
                registry.instance_caps_revision("xai_oauth"),
            )
        };
        let mut model = model_record("xai_oauth");
        model.provider_caps_revision = caps_revision;
        model.extra_headers.insert(
            crate::providers::oauth_refresh::OAUTH_AUTH_EPOCH_HEADER.into(),
            epoch.to_string(),
        );
        model.extra_headers.insert(
            crate::caps::caps::MODEL_BASE_PROVIDER_HEADER.into(),
            "xai_oauth".into(),
        );
        let receipt = crate::providers::oauth_refresh::prepare_pinned_oauth_dispatch_receipt(
            &app.gcx, &model,
        )
        .await
        .unwrap()
        .expect("an OAuth model resolves a receipt");
        {
            let mut registry = app.gcx.providers.write().await;
            registry
                .get_mut("xai_oauth")
                .unwrap()
                .add_custom_model("unrelated".into(), Default::default());
            registry
                .get_mut_for_model_selection("xai_oauth")
                .unwrap()
                .set_model_enabled("other", false);
            let mut rotation = registry
                .get_mut_for_oauth_rotation("xai_oauth", true)
                .unwrap();
            rotation
                .as_any_mut()
                .downcast_mut::<XAIOAuthProvider>()
                .unwrap()
                .oauth_tokens
                .access_token = "rotated-access".into();
        }
        receipt
            .ensure_current(&app.gcx)
            .await
            .expect("edits to other models and a same-account rotation keep the receipt");
        app.gcx
            .providers
            .write()
            .await
            .get_mut_for_model_selection("xai_oauth")
            .unwrap()
            .set_model_enabled("model", false);
        assert!(
            receipt.ensure_current(&app.gcx).await.is_err(),
            "its own model changed"
        );
    }

    #[tokio::test]
    async fn a_connect_error_resend_binds_the_newest_bearer() {
        use crate::providers::xai_oauth::XAIOAuthProvider;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let app = app_with_privacy_policy(privacy_policy("xai_oauth")).await;
        let mut provider = XAIOAuthProvider::default();
        provider.enabled = true;
        provider.oauth_tokens.access_token = "prepared-access".into();
        provider.oauth_tokens.expires_at = i64::MAX;
        provider.enabled_models.push("model".into());
        let (epoch, caps_revision) = {
            let mut registry = app.gcx.providers.write().await;
            registry.add(Box::new(provider));
            (
                registry.auth_epoch("xai_oauth").unwrap(),
                registry.instance_caps_revision("xai_oauth"),
            )
        };
        // Nothing listens yet, so the first connection is refused.
        let address = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let mut model = model_record("xai_oauth");
        model.endpoint = format!("http://{address}/v1/chat/completions");
        model.provider_caps_revision = caps_revision;
        model.extra_headers.insert(
            crate::providers::oauth_refresh::OAUTH_AUTH_EPOCH_HEADER.into(),
            epoch.to_string(),
        );
        model.extra_headers.insert(
            crate::caps::caps::MODEL_BASE_PROVIDER_HEADER.into(),
            "xai_oauth".into(),
        );
        stamp_published(&app, &mut model).await;
        let (entered, mut entry) = tokio::sync::mpsc::unbounded_channel();
        let release = tokio_util::sync::CancellationToken::new();
        let _release_on_failure = release.clone().drop_guard();
        let send = tokio::spawn({
            let app = app.clone();
            CONNECT_RETRY_GATE.scope((entered, release.clone()), async move {
                let params = controlled_params(&model, None, None);
                run_llm_stream(app, params, &mut ReplayCollector::default()).await
            })
        });
        entry
            .recv()
            .await
            .expect("the first connection must be refused");
        {
            let mut registry = app.gcx.providers.write().await;
            let mut rotation = registry
                .get_mut_for_oauth_rotation("xai_oauth", true)
                .unwrap();
            rotation
                .as_any_mut()
                .downcast_mut::<XAIOAuthProvider>()
                .unwrap()
                .oauth_tokens
                .access_token = "rotated-access".into();
        }
        let listener = tokio::net::TcpListener::bind(address).await.unwrap();
        release.cancel();
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .expect("the resend must connect")
            .unwrap();
        let mut head = Vec::new();
        let mut chunk = [0; 4096];
        while !head.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
            let read = socket.read(&mut chunk).await.unwrap();
            assert_ne!(read, 0);
            head.extend_from_slice(&chunk[..read]);
        }
        let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
        assert!(
            head.contains("authorization: bearer rotated-access"),
            "{head}"
        );
        socket
            .write_all(
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        assert!(send.await.unwrap().is_err());
    }

    async fn rotate_xai_bearer(app: &AppState, token: &str) {
        use crate::providers::xai_oauth::XAIOAuthProvider;
        let mut registry = app.gcx.providers.write().await;
        let mut rotation = registry
            .get_mut_for_oauth_rotation("xai_oauth", true)
            .unwrap();
        rotation
            .as_any_mut()
            .downcast_mut::<XAIOAuthProvider>()
            .unwrap()
            .oauth_tokens
            .access_token = token.into();
    }

    #[tokio::test]
    async fn a_resend_after_rotations_back_and_forth_carries_the_newest_bearer() {
        use crate::providers::xai_oauth::XAIOAuthProvider;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let app = app_with_privacy_policy(privacy_policy("xai_oauth")).await;
        let mut provider = XAIOAuthProvider::default();
        provider.enabled = true;
        provider.oauth_tokens.access_token = "access-a".into();
        provider.oauth_tokens.expires_at = i64::MAX;
        provider.enabled_models.push("model".into());
        let (epoch, caps_revision) = {
            let mut registry = app.gcx.providers.write().await;
            registry.add(Box::new(provider));
            (
                registry.auth_epoch("xai_oauth").unwrap(),
                registry.instance_caps_revision("xai_oauth"),
            )
        };
        // Nothing listens yet, so the first connection is refused.
        let address = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let mut model = model_record("xai_oauth");
        model.endpoint = format!("http://{address}/v1/chat/completions");
        model.provider_caps_revision = caps_revision;
        model.extra_headers.insert(
            crate::providers::oauth_refresh::OAUTH_AUTH_EPOCH_HEADER.into(),
            epoch.to_string(),
        );
        model.extra_headers.insert(
            crate::caps::caps::MODEL_BASE_PROVIDER_HEADER.into(),
            "xai_oauth".into(),
        );
        stamp_published(&app, &mut model).await;
        let (prepared, mut preparing) = tokio::sync::mpsc::unbounded_channel();
        let prepare_release = tokio_util::sync::CancellationToken::new();
        let _prepare_on_failure = prepare_release.clone().drop_guard();
        let (refused, mut refusing) = tokio::sync::mpsc::unbounded_channel();
        let retry_release = tokio_util::sync::CancellationToken::new();
        let _retry_on_failure = retry_release.clone().drop_guard();
        let send = tokio::spawn({
            let app = app.clone();
            let prepare_gate = (prepared, prepare_release.clone());
            let retry_gate = (refused, retry_release.clone());
            WIRE_PREPARATION_GATE.scope(
                prepare_gate,
                CONNECT_RETRY_GATE.scope(retry_gate, async move {
                    let params = controlled_params(&model, None, None);
                    run_llm_stream(app, params, &mut ReplayCollector::default()).await
                }),
            )
        });
        preparing
            .recv()
            .await
            .expect("the request must be prepared with bearer A");
        rotate_xai_bearer(&app, "access-b").await;
        prepare_release.cancel();
        refusing
            .recv()
            .await
            .expect("the send bound to bearer B must be refused at connect");
        rotate_xai_bearer(&app, "access-a").await;
        let listener = tokio::net::TcpListener::bind(address).await.unwrap();
        retry_release.cancel();
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .expect("the resend must connect")
            .unwrap();
        let mut head = Vec::new();
        let mut chunk = [0; 4096];
        while !head.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
            let read = socket.read(&mut chunk).await.unwrap();
            assert_ne!(read, 0);
            head.extend_from_slice(&chunk[..read]);
        }
        let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
        assert!(
            head.contains("authorization: bearer access-a"),
            "the resend kept bearer B: {head}"
        );
        socket
            .write_all(
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        assert!(send.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn a_discovery_timeout_never_withdraws_a_discovered_model() {
        use crate::caps::DISCOVERY_FIXTURE;
        use crate::client_state::refresh::tests as refresh;
        for withdrawal in ["timed out", "deselected"] {
            let app = app_with_privacy_policy(privacy_policy("openai")).await;
            let mut provider = crate::providers::create_provider("openai").unwrap();
            let yaml = "api_key: fixture-key\nenabled: true\nenabled_models: [discovered]\n";
            provider
                .provider_settings_apply(serde_yaml::from_str(yaml).unwrap())
                .unwrap();
            app.gcx.providers.write().await.add(provider);
            // A full rebuild publishes a model only discovery lists.
            let model = refresh::discovered_model("discovered");
            let discovered = refresh::discovered_caps(&app.gcx, "openai", vec![model]).await;
            crate::global_context::tests::publish_test_rebuild(&app.gcx, discovered)
                .await
                .unwrap();
            let published = app.gcx.published_chat_caps.load_full().unwrap();
            // An unpinned request, such as a subchat, prepared its record from it.
            let model = published.caps.chat_models["openai/discovered"].base.clone();
            if withdrawal == "deselected" {
                app.gcx
                    .providers
                    .write()
                    .await
                    .get_mut_for_model_selection("openai")
                    .unwrap()
                    .set_model_enabled("discovered", false);
            }
            // The next full rebuild's discovery never answers.
            let fixture = (HashMap::from([("openai".to_owned(), None)]), Duration::ZERO);
            DISCOVERY_FIXTURE
                .scope(
                    fixture,
                    crate::global_context::tests::rebuild_for_test(&app.gcx),
                )
                .await
                .unwrap();
            let rebuilt = app.gcx.published_chat_caps.load_full().unwrap();
            assert!(
                !Arc::ptr_eq(&rebuilt.caps, &published.caps),
                "{withdrawal}: not rebuilt"
            );
            let (hook, mut attempts) = tokio::sync::mpsc::unbounded_channel();
            let send = tokio::spawn({
                let app = app.clone();
                HTTP_ATTEMPT_HOOK.scope(hook, async move {
                    let params = controlled_params(&model, None, None);
                    run_llm_stream(app, params, &mut ReplayCollector::default()).await
                })
            });
            if withdrawal == "timed out" {
                let (_, respond) = attempts
                    .recv()
                    .await
                    .expect("a discovery timeout withdrew the model");
                let _ = respond.send(provider_attempt_response(reqwest::StatusCode::BAD_REQUEST));
                assert!(send.await.unwrap().is_err());
            } else {
                let refused = assert_refused(send, &mut attempts).await;
                assert_eq!(refused.message, MODEL_GONE, "{withdrawal}");
            }
        }
    }

    #[tokio::test]
    async fn a_fallback_listing_never_withdraws_a_model_its_provider_still_selects() {
        use crate::caps::DISCOVERY_FIXTURE;
        use crate::client_state::refresh::tests as refresh;
        for deselected in [false, true] {
            let app = app_with_privacy_policy(privacy_policy("openai")).await;
            let mut provider = crate::providers::create_provider("openai").unwrap();
            let yaml = "api_key: fixture-key\nenabled: true\nenabled_models: [discovered]\n";
            provider
                .provider_settings_apply(serde_yaml::from_str(yaml).unwrap())
                .unwrap();
            app.gcx.providers.write().await.add(provider);
            let model = refresh::discovered_model("discovered");
            let discovered = refresh::discovered_caps(&app.gcx, "openai", vec![model]).await;
            crate::global_context::tests::publish_test_rebuild(&app.gcx, discovered)
                .await
                .unwrap();
            let published = app.gcx.published_chat_caps.load_full().unwrap();
            // An unpinned request, such as a subchat, prepared its record from it.
            let model = published.caps.chat_models["openai/discovered"].base.clone();
            if deselected {
                app.gcx
                    .providers
                    .write()
                    .await
                    .get_mut_for_model_selection("openai")
                    .unwrap()
                    .set_model_enabled("discovered", false);
            }
            // Discovery fails without timing out and the provider answers with its fallback
            // list, the custom models alone, so the next publication omits the model.
            let fallback = app
                .gcx
                .providers
                .read()
                .await
                .get("openai")
                .unwrap()
                .get_custom_models_only();
            assert!(fallback.iter().all(|listed| listed.id != "discovered"));
            let fixture = (
                HashMap::from([("openai".to_owned(), Some(fallback))]),
                Duration::ZERO,
            );
            DISCOVERY_FIXTURE
                .scope(
                    fixture,
                    crate::global_context::tests::rebuild_for_test(&app.gcx),
                )
                .await
                .unwrap();
            let rebuilt = app.gcx.published_chat_caps.load_full().unwrap();
            assert!(!rebuilt.caps.chat_models.contains_key("openai/discovered"));
            assert_eq!(
                rebuilt.provider_revisions.get("openai"),
                model.provider_caps_revision.as_ref(),
                "the omitting publication is current for the record's provider revision",
            );
            let (hook, mut attempts) = tokio::sync::mpsc::unbounded_channel();
            let send = tokio::spawn({
                let app = app.clone();
                HTTP_ATTEMPT_HOOK.scope(hook, async move {
                    let params = controlled_params(&model, None, None);
                    run_llm_stream(app, params, &mut ReplayCollector::default()).await
                })
            });
            if deselected {
                // The committed selection, not the listing, withdraws the model.
                let refused = assert_refused(send, &mut attempts).await;
                assert_eq!(refused.message, MODEL_GONE);
            } else {
                let (_, respond) = attempts
                    .recv()
                    .await
                    .expect("a fallback listing withdrew a model its provider still selects");
                let _ = respond.send(provider_attempt_response(reqwest::StatusCode::BAD_REQUEST));
                assert!(send.await.unwrap().is_err());
            }
            assert!(attempts.recv().await.is_none());
        }
    }

    /// Sends `model` as an unpinned request, such as a subchat's, retained from an earlier
    /// publication.
    fn retained_send(
        app: &AppState,
        model: &BaseModelRecord,
    ) -> (
        tokio::task::JoinHandle<Result<LlmStreamOutcome, LlmStreamError>>,
        tokio::sync::mpsc::UnboundedReceiver<HeldHttpAttempt>,
    ) {
        let (hook, attempts) = tokio::sync::mpsc::unbounded_channel();
        let app = app.clone();
        let params = controlled_params(model, None, None);
        let send = tokio::spawn(HTTP_ATTEMPT_HOOK.scope(hook, async move {
            run_llm_stream(app, params, &mut ReplayCollector::default()).await
        }));
        (send, attempts)
    }

    const LITELLM_SELECTED_YAML: &str = "endpoint: https://proxy.invalid\napi_key: proxy-key\nenabled: true\nenabled_models: [custom-only]\ncustom_models:\n  custom-only: {n_ctx: 8192}\n";
    const LITELLM_UNSELECTED_YAML: &str = "endpoint: https://proxy.invalid\napi_key: proxy-key\nenabled: true\nenabled_models: []\ncustom_models:\n  custom-only: {n_ctx: 8192}\n";

    /// A LiteLLM proxy whose full discovery published the proxy alias `proxy-alias` and the
    /// custom-only `custom-only`.
    async fn litellm_published_app() -> (AppState, Arc<crate::global_context::PublishedChatCaps>) {
        use crate::caps::DISCOVERY_FIXTURE;
        use crate::client_state::refresh::tests as refresh;
        let app = app_with_privacy_policy(privacy_policy("litellm")).await;
        let providers = app.gcx.config_dir.join("providers.d");
        std::fs::create_dir_all(&providers).unwrap();
        std::fs::write(providers.join("litellm.yaml"), LITELLM_SELECTED_YAML).unwrap();
        crate::providers::http::ensure_provider_for_model_management(app.gcx.clone(), "litellm")
            .await
            .unwrap();
        let listed = vec![
            refresh::discovered_model("proxy-alias"),
            refresh::discovered_model("custom-only"),
        ];
        let fixture = (
            HashMap::from([("litellm".to_owned(), Some(listed))]),
            Duration::ZERO,
        );
        DISCOVERY_FIXTURE
            .scope(
                fixture,
                crate::global_context::tests::rebuild_for_test(&app.gcx),
            )
            .await
            .unwrap();
        let published = app.gcx.published_chat_caps.load_full().unwrap();
        (app, published)
    }

    #[tokio::test]
    async fn a_retained_record_of_a_custom_only_model_dropped_from_its_selection_is_refused() {
        use crate::client_state::refresh::tests as refresh;
        for settings_api in [false, true] {
            let (app, published) = litellm_published_app().await;
            // A subchat holds the record of the custom-only model.
            let model = published.caps.chat_models["litellm/custom-only"]
                .base
                .clone();
            let revision = app
                .gcx
                .providers
                .read()
                .await
                .instance_caps_revision("litellm");
            // Its only selection entry is removed without a disabled entry, which the
            // provider's selection alone still reads as selected.
            if settings_api {
                let settings = serde_yaml::from_str(LITELLM_UNSELECTED_YAML).unwrap();
                crate::providers::http::update_provider_settings(
                    app.gcx.clone(),
                    "litellm",
                    settings,
                )
                .await
                .unwrap();
            } else {
                let mut replacement = crate::providers::create_provider("litellm").unwrap();
                replacement
                    .provider_settings_apply(serde_yaml::from_str(LITELLM_UNSELECTED_YAML).unwrap())
                    .unwrap();
                app.gcx.providers.write().await.add(replacement);
            }
            {
                let registry = app.gcx.providers.read().await;
                assert_eq!(
                    registry.instance_caps_revision("litellm"),
                    revision,
                    "a selection-only edit"
                );
                assert!(registry
                    .get("litellm")
                    .unwrap()
                    .model_selected("custom-only"));
            }
            assert!(refresh::republish_local_caps(&app.gcx).await);
            let republished = app.gcx.published_chat_caps.load_full().unwrap();
            assert!(!republished
                .caps
                .chat_models
                .contains_key("litellm/custom-only"));
            let (send, mut attempts) = retained_send(&app, &model);
            let refused = assert_refused(send, &mut attempts).await;
            assert_eq!(refused.message, MODEL_GONE, "settings API: {settings_api}");
            assert!(attempts.recv().await.is_none());
        }
    }

    #[tokio::test]
    async fn a_discovered_proxy_alias_omitted_by_a_fallback_listing_still_dispatches() {
        use crate::caps::DISCOVERY_FIXTURE;
        let (app, published) = litellm_published_app().await;
        let model = published.caps.chat_models["litellm/proxy-alias"]
            .base
            .clone();
        // Discovery fails without timing out and the proxy reports its fallback list, the
        // custom models alone, so the next publication omits the alias.
        let fallback = app
            .gcx
            .providers
            .read()
            .await
            .get("litellm")
            .unwrap()
            .get_custom_models_only();
        assert!(fallback.iter().all(|listed| listed.id != "proxy-alias"));
        let fixture = (
            HashMap::from([("litellm".to_owned(), Some(fallback))]),
            Duration::ZERO,
        );
        DISCOVERY_FIXTURE
            .scope(
                fixture,
                crate::global_context::tests::rebuild_for_test(&app.gcx),
            )
            .await
            .unwrap();
        let rebuilt = app.gcx.published_chat_caps.load_full().unwrap();
        assert!(!rebuilt.caps.chat_models.contains_key("litellm/proxy-alias"));
        let (send, mut attempts) = retained_send(&app, &model);
        let (_, respond) = attempts
            .recv()
            .await
            .expect("a fallback listing withdrew a discovered alias");
        let _ = respond.send(provider_attempt_response(reqwest::StatusCode::BAD_REQUEST));
        assert!(send.await.unwrap().is_err());
        assert!(attempts.recv().await.is_none());
    }

    #[tokio::test]
    async fn a_leftover_alias_entry_never_keeps_a_deselected_custom_model_dispatchable() {
        use crate::caps::DISCOVERY_FIXTURE;
        use crate::client_state::refresh::tests as refresh;
        use crate::providers::google_gemini::GoogleGeminiProvider;
        let app = app_with_privacy_policy(privacy_policy("google_gemini")).await;
        app.gcx
            .providers
            .write()
            .await
            .add(Box::new(GoogleGeminiProvider {
                api_key: "fixture-key".into(),
                enabled: true,
                // The exact entry and a leftover alias-qualified one both name the model.
                enabled_models: vec!["my-model".into(), "google/my-model".into()],
                custom_models: HashMap::from([(
                    "my-model".into(),
                    refact_core::provider_types::CustomModelConfig {
                        n_ctx: Some(8192),
                        ..Default::default()
                    },
                )]),
            }));
        let fixture = (
            HashMap::from([(
                "google_gemini".to_owned(),
                Some(vec![refresh::discovered_model("my-model")]),
            )]),
            Duration::ZERO,
        );
        DISCOVERY_FIXTURE
            .scope(
                fixture,
                crate::global_context::tests::rebuild_for_test(&app.gcx),
            )
            .await
            .unwrap();
        let published = app.gcx.published_chat_caps.load_full().unwrap();
        let model = published.caps.chat_models["google_gemini/my-model"]
            .base
            .clone();
        // The UI deselects the model by its id; the leftover alias entry stays.
        {
            let mut registry = app.gcx.providers.write().await;
            registry
                .get_mut_for_model_selection("google_gemini")
                .unwrap()
                .set_model_enabled("my-model", false);
            assert!(
                registry
                    .get("google_gemini")
                    .unwrap()
                    .model_selected("my-model"),
                "the union still selects it"
            );
        }
        assert!(refresh::republish_local_caps(&app.gcx).await);
        assert!(!app
            .gcx
            .published_chat_caps
            .load_full()
            .unwrap()
            .caps
            .chat_models
            .contains_key("google_gemini/my-model"));
        let (send, mut attempts) = retained_send(&app, &model);
        let refused = assert_refused(send, &mut attempts).await;
        assert_eq!(refused.message, MODEL_GONE);
        assert!(attempts.recv().await.is_none());
    }

    #[tokio::test]
    async fn an_instance_prefixed_model_is_authorized_by_the_id_its_provider_lists() {
        use crate::caps::DISCOVERY_FIXTURE;
        use crate::client_state::refresh::tests as refresh;
        use crate::providers::{instance::ProviderInstance, openrouter::OpenRouterProvider};
        let app = app_with_privacy_policy(privacy_policy("openrouter")).await;
        let router = || OpenRouterProvider {
            api_key: "fixture-key".into(),
            enabled: true,
            enabled_models: vec!["openrouter/auto".into(), "vendor/model".into()],
            ..Default::default()
        };
        {
            let mut registry = app.gcx.providers.write().await;
            registry.add(Box::new(router()));
            registry.add(Box::new(ProviderInstance::from_inner(
                "openrouter_2",
                Box::new(router()),
            )));
        }
        let listed = || {
            Some(vec![
                refresh::discovered_model("openrouter/auto"),
                refresh::discovered_model("vendor/model"),
            ])
        };
        let fixture = (
            HashMap::from([
                ("openrouter".to_owned(), listed()),
                ("openrouter_2".to_owned(), listed()),
            ]),
            Duration::ZERO,
        );
        DISCOVERY_FIXTURE
            .scope(
                fixture,
                crate::global_context::tests::rebuild_for_test(&app.gcx),
            )
            .await
            .unwrap();
        let published = app.gcx.published_chat_caps.load_full().unwrap();
        // On its default instance the listed id keeps the instance name as the chat id.
        for id in [
            "openrouter/auto",
            "openrouter/vendor/model",
            "openrouter_2/openrouter/auto",
        ] {
            assert!(published.caps.chat_models.contains_key(id), "{id}");
        }
        let auto = published.caps.chat_models["openrouter/auto"].base.clone();
        let pin = PublishedProvider::published(&auto.id, &published);
        let (send, mut entry, release, mut attempts) = held_send(&app, &auto, Some(pin));
        let _release_on_failure = release.clone().drop_guard();
        entry
            .recv()
            .await
            .expect("the send must reach wire preparation");
        // The UI disables the model by the id the provider lists.
        app.gcx
            .providers
            .write()
            .await
            .get_mut_for_model_selection("openrouter")
            .unwrap()
            .set_model_enabled("openrouter/auto", false);
        release.cancel();
        assert_refused(send, &mut attempts).await;
        assert!(
            attempts.recv().await.is_none(),
            "a disabled model reached the provider"
        );
        // A local refresh does not republish it, so no new turn resolves it.
        assert!(refresh::republish_local_caps(&app.gcx).await);
        let republished = app.gcx.published_chat_caps.load_full().unwrap();
        assert!(
            crate::caps::resolve_chat_model(republished.caps.clone(), "openrouter/auto").is_err()
        );
        // The ordinary id, and the second instance's own `openrouter/auto`, are unaffected.
        for id in ["openrouter/vendor/model", "openrouter_2/openrouter/auto"] {
            let model = republished.caps.chat_models[id].base.clone();
            let pin = PublishedProvider::published(id, &republished);
            let (send, mut entry, release, mut attempts) = held_send(&app, &model, Some(pin));
            let _release_on_failure = release.clone().drop_guard();
            entry
                .recv()
                .await
                .expect("the send must reach wire preparation");
            release.cancel();
            let (_, respond) = attempts.recv().await.expect(id);
            let _ = respond.send(provider_attempt_response(reqwest::StatusCode::BAD_REQUEST));
            assert!(send.await.unwrap().is_err(), "{id}");
        }
    }

    /// `auto` and `openrouter/auto` are distinct models of instance `openrouter` that its
    /// listings project to one chat id, `openrouter/auto`.
    fn colliding_router_record(listed: &str) -> BaseModelRecord {
        let mut model = model_record("openrouter");
        model.id = "openrouter/auto".into();
        model.name = listed.into();
        model.api_key = "fixture-key".into();
        model
    }

    async fn discover_colliding_api_models(
    ) -> (AppState, Arc<crate::global_context::PublishedChatCaps>) {
        use crate::caps::DISCOVERY_FIXTURE;
        use crate::client_state::refresh::tests::discovered_model;
        use crate::providers::openrouter::OpenRouterProvider;
        const LISTED: [&str; 2] = ["d10-unlisted-fixture", "openrouter/d10-unlisted-fixture"];
        let app = app_with_privacy_policy(privacy_policy("openrouter")).await;
        app.gcx
            .providers
            .write()
            .await
            .add(Box::new(OpenRouterProvider {
                api_key: "fixture-key".into(),
                enabled: true,
                enabled_models: LISTED.map(str::to_owned).into(),
                ..Default::default()
            }));
        let models = LISTED.into_iter().map(discovered_model).collect();
        DISCOVERY_FIXTURE
            .scope(
                (
                    HashMap::from([("openrouter".into(), Some(models))]),
                    Duration::ZERO,
                ),
                crate::global_context::tests::rebuild_for_test(&app.gcx),
            )
            .await
            .unwrap();
        let published = app.gcx.published_chat_caps.load_full().unwrap();
        let winner = &published.caps.chat_models[LISTED[1]].base;
        assert_eq!(crate::caps::provider_model_id(winner), LISTED[1]);
        let mut registry = app.gcx.providers.write().await;
        let provider = registry.get("openrouter").unwrap();
        let catalog = provider.get_available_models_from_caps(&published.caps.model_caps);
        assert!(catalog
            .iter()
            .all(|model| !LISTED.contains(&model.id.as_str())));
        registry
            .get_mut_for_model_selection("openrouter")
            .unwrap()
            .set_model_enabled(LISTED[1], false);
        drop(registry);
        (app, published)
    }

    #[tokio::test]
    async fn d10_api_only_collision_survivor_is_locally_published() {
        use crate::client_state::refresh::tests::republish_local_caps;
        let (app, full) = discover_colliding_api_models().await;
        assert!(republish_local_caps(&app.gcx).await);
        let local = app.gcx.published_chat_caps.load_full().unwrap();
        assert_eq!(local.discovery_sequence, full.discovery_sequence);
        let model = &local.caps.chat_models["openrouter/d10-unlisted-fixture"].base;
        assert_eq!(
            crate::caps::provider_model_id(model),
            "d10-unlisted-fixture"
        );
    }

    #[tokio::test]
    async fn d10_api_only_collision_survivor_is_re_resolved_by_exact_listing() {
        let (app, published) = discover_colliding_api_models().await;
        let mut retained = colliding_router_record("d10-unlisted-fixture");
        retained.id = "openrouter/d10-unlisted-fixture".into();
        let (resolved, _) = committed_chat_model(&app.gcx, &retained, &published).unwrap();
        assert_eq!(
            crate::caps::provider_model_id(&resolved.base),
            "d10-unlisted-fixture"
        );
    }

    #[tokio::test]
    async fn a_retained_record_never_adopts_the_pin_of_a_sibling_with_its_chat_id() {
        use crate::providers::openrouter::OpenRouterProvider;
        let app = app_with_privacy_policy(privacy_policy("openrouter")).await;
        app.gcx
            .providers
            .write()
            .await
            .add(Box::new(OpenRouterProvider {
                api_key: "fixture-key".into(),
                enabled: true,
                enabled_models: vec!["auto".into(), "openrouter/auto".into()],
                ..Default::default()
            }));
        // A subchat retained the record of `auto`, with a caps revision but no authority.
        let mut old = colliding_router_record("auto");
        old.provider_caps_revision = app
            .gcx
            .providers
            .read()
            .await
            .instance_caps_revision("openrouter");
        // A selection-only edit deselects `auto`; the current publication lists the sibling.
        app.gcx
            .providers
            .write()
            .await
            .get_mut_for_model_selection("openrouter")
            .unwrap()
            .set_model_enabled("auto", false);
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.chat_models.insert(
            "openrouter/auto".into(),
            Arc::new(crate::caps::ChatModelRecord {
                base: colliding_router_record("openrouter/auto"),
                ..Default::default()
            }),
        );
        crate::global_context::tests::install_stamped_caps(
            &app.gcx,
            Arc::new(caps),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_secs(),
        )
        .await;
        let published = app.gcx.published_chat_caps.load_full().unwrap();
        assert_eq!(
            published.provider_revisions.get("openrouter"),
            old.provider_caps_revision.as_ref(),
            "a selection-only edit keeps the caps revision",
        );
        let (send, mut attempts) = retained_send(&app, &old);
        let refused = assert_refused(send, &mut attempts).await;
        assert_eq!(refused.message, MODEL_GONE);
        assert!(
            attempts.recv().await.is_none(),
            "the deselected model went out under its sibling's pin"
        );
    }

    #[tokio::test]
    async fn committed_re_resolution_never_returns_a_sibling_with_its_chat_id() {
        use crate::providers::openrouter::OpenRouterProvider;
        let app = app_with_privacy_policy(privacy_policy("openrouter")).await;
        // Only the sibling is in the provider's own listing, as a custom model.
        app.gcx
            .providers
            .write()
            .await
            .add(Box::new(OpenRouterProvider {
                api_key: "fixture-key".into(),
                enabled: true,
                enabled_models: vec!["auto".into(), "openrouter/auto".into()],
                custom_models: HashMap::from([(
                    "openrouter/auto".into(),
                    refact_core::provider_types::CustomModelConfig {
                        n_ctx: Some(8192),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            }));
        crate::global_context::tests::install_stamped_caps(
            &app.gcx,
            Arc::new(crate::caps::CodeAssistantCaps::default()),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_secs(),
        )
        .await;
        let published = app.gcx.published_chat_caps.load_full().unwrap();
        // A request retained `auto`'s record under an authority that no longer holds.
        let mut old = colliding_router_record("auto");
        old.provider_caps_revision = app
            .gcx
            .providers
            .read()
            .await
            .instance_caps_revision("openrouter");
        old.provider_model_authority = Some([7; 32]);
        let resolved = committed_chat_model(&app.gcx, &old, &published);
        assert_eq!(
            resolved.err().as_deref(),
            Some(MODEL_GONE),
            "the sibling was re-resolved for `auto`"
        );
        let (send, mut attempts) = retained_send(&app, &old);
        let refused = assert_refused(send, &mut attempts).await;
        assert_eq!(refused.message, MODEL_GONE);
        assert!(
            attempts.recv().await.is_none(),
            "the sibling went out for `auto`"
        );
    }

    #[tokio::test]
    async fn committed_re_resolution_finds_a_selected_model_beside_a_sibling_with_its_chat_id() {
        use crate::providers::openrouter::OpenRouterProvider;
        let app = app_with_privacy_policy(privacy_policy("openrouter")).await;
        // Both models are selected and listed. `openrouter/auto` sorts after `auto`, so a
        // map keyed by chat id keeps only the sibling.
        let custom = || refact_core::provider_types::CustomModelConfig {
            n_ctx: Some(8192),
            ..Default::default()
        };
        app.gcx
            .providers
            .write()
            .await
            .add(Box::new(OpenRouterProvider {
                api_key: "fixture-key".into(),
                enabled: true,
                enabled_models: vec!["auto".into(), "openrouter/auto".into()],
                custom_models: HashMap::from([
                    ("auto".into(), custom()),
                    ("openrouter/auto".into(), custom()),
                ]),
                ..Default::default()
            }));
        crate::global_context::tests::install_stamped_caps(
            &app.gcx,
            Arc::new(crate::caps::CodeAssistantCaps::default()),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_secs(),
        )
        .await;
        let published = app.gcx.published_chat_caps.load_full().unwrap();
        // Each request retained its own record under an authority that no longer holds, as
        // after an endpoint or key edit.
        let retained = |listed: &str, revision| {
            let mut old = colliding_router_record(listed);
            old.provider_caps_revision = revision;
            old.provider_model_authority = Some([7; 32]);
            old
        };
        let revision = app
            .gcx
            .providers
            .read()
            .await
            .instance_caps_revision("openrouter");
        for listed in ["auto", "openrouter/auto"] {
            let (record, _) =
                committed_chat_model(&app.gcx, &retained(listed, revision), &published)
                    .unwrap_or_else(|error| panic!("{listed} is still selected: {error}"));
            assert_eq!(record.base.id, "openrouter/auto");
            assert_eq!(
                crate::caps::provider_model_id(&record.base),
                listed,
                "re-resolved to the sibling"
            );
        }
        // Each retained record sends its own listed id, exactly once.
        tokio::time::timeout(Duration::from_secs(5), async {
            for listed in ["auto", "openrouter/auto"] {
                let (send, mut attempts) = retained_send(&app, &retained(listed, revision));
                let (request, respond) = attempts
                    .recv()
                    .await
                    .unwrap_or_else(|| panic!("the selected `{listed}` must reach the provider"));
                let body: Value = serde_json::from_slice(
                    request.body().and_then(reqwest::Body::as_bytes).unwrap(),
                )
                .unwrap();
                assert_eq!(body["model"], listed);
                assert!(respond
                    .send(provider_attempt_response(reqwest::StatusCode::BAD_REQUEST))
                    .is_ok());
                assert!(attempts.recv().await.is_none(), "`{listed}` was replayed");
                assert!(send.await.unwrap().is_err(), "the mock refused the request");
            }
        })
        .await
        .expect("both exact models must dispatch without replay");
    }

    #[tokio::test]
    async fn an_alias_qualified_entry_never_makes_an_exact_provider_model_dispatchable() {
        use crate::providers::openrouter::OpenRouterProvider;
        let app = app_with_privacy_policy(privacy_policy("openrouter")).await;
        let revision = {
            let mut registry = app.gcx.providers.write().await;
            registry.add(Box::new(OpenRouterProvider {
                api_key: "fixture-key".into(),
                enabled: true,
                // The only entry naming the model qualifies it with the provider's name.
                enabled_models: vec!["openrouter/vendor/model".into()],
                ..Default::default()
            }));
            registry.instance_caps_revision("openrouter")
        };
        let mut model = model_record("openrouter");
        model.id = "openrouter/vendor/model".into();
        model.name = "vendor/model".into();
        model.api_key = "fixture-key".into();
        model.provider_caps_revision = revision;
        // The request lags an unrelated edit, so it is rebuilt from the committed provider
        // under the capabilities the current publication lists.
        app.gcx
            .providers
            .write()
            .await
            .get_mut("openrouter")
            .unwrap()
            .add_custom_model("unrelated".into(), Default::default());
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.model_caps = Arc::new(HashMap::from([(
            "openrouter/vendor/model".to_owned(),
            refact_core::model_caps::ModelCapabilities {
                n_ctx: 8192,
                ..Default::default()
            },
        )]));
        crate::global_context::tests::install_stamped_caps(
            &app.gcx,
            Arc::new(caps),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_secs(),
        )
        .await;
        let (hook, mut attempts) = tokio::sync::mpsc::unbounded_channel();
        let send = tokio::spawn({
            let app = app.clone();
            HTTP_ATTEMPT_HOOK.scope(hook, async move {
                let params = controlled_params(&model, None, None);
                run_llm_stream(app, params, &mut ReplayCollector::default()).await
            })
        });
        let refused = assert_refused(send, &mut attempts).await;
        assert_eq!(refused.message, MODEL_GONE);
        assert!(attempts.recv().await.is_none());
    }

    #[tokio::test]
    async fn disabling_a_model_never_refuses_a_sibling_with_the_same_name() {
        let models = [("openai/gpt-4o", 8192), ("azure/gpt-4o", 8192)];
        let app = custom_provider_app(&custom_provider_yaml(
            "openai/gpt-4o, azure/gpt-4o",
            &models,
        ))
        .await;
        let published = app.gcx.published_chat_caps.load_full().unwrap();
        let openai = published.caps.chat_models["custom/openai/gpt-4o"]
            .base
            .clone();
        let azure = published.caps.chat_models["custom/azure/gpt-4o"]
            .base
            .clone();
        let (send, mut entry, release, mut attempts) = held_send(&app, &openai, None);
        let _release_on_failure = release.clone().drop_guard();
        entry
            .recv()
            .await
            .expect("the send must reach wire preparation");
        crate::providers::http::set_provider_model_enabled(
            app.gcx.clone(),
            "custom",
            "azure/gpt-4o",
            false,
        )
        .await
        .unwrap();
        release.cancel();
        let (_, respond) = attempts
            .recv()
            .await
            .expect("the sibling must stay dispatchable");
        let _ = respond.send(provider_attempt_response(reqwest::StatusCode::BAD_REQUEST));
        assert!(send.await.unwrap().is_err());
        assert!(attempts.recv().await.is_none());
        let azure_pin = PublishedProvider::published(&azure.id, &published);
        assert!(azure_pin
            .verify_published(&app.gcx.provider_dispatch_authority)
            .is_err());

        crate::providers::http::set_provider_model_enabled(
            app.gcx.clone(),
            "custom",
            "azure/gpt-4o",
            true,
        )
        .await
        .unwrap();
        assert!(azure_pin
            .verify_published(&app.gcx.provider_dispatch_authority)
            .is_ok());
        assert!(committed_model_available(&app.gcx, &published, &azure));
    }

    #[tokio::test]
    async fn an_established_pin_refuses_a_changed_route_instead_of_rebinding() {
        let server = counting_server(Some("400 Bad Request")).await;
        let moved = counting_server(Some("400 Bad Request")).await;
        let app = app_with_privacy_policy(privacy_policy("custom")).await;
        let provider = |endpoint: &str| crate::providers::custom::CustomProvider {
            enabled: true,
            chat_endpoint: endpoint.to_owned(),
            enabled_models: vec!["fixture-model".into()],
            custom_models: HashMap::from([("fixture-model".into(), Default::default())]),
            ..Default::default()
        };
        app.model
            .providers
            .write()
            .await
            .add(Box::new(provider(&server.endpoint)));
        let caps = crate::global_context::refresh_caps_if_needed(&app.gcx, 0)
            .await
            .unwrap();
        let model = caps.chat_models["custom/fixture-model"].base.clone();
        let published = app.gcx.published_chat_caps.load_full().unwrap();
        // The turn was prepared under this pin before the endpoint changed.
        let pin = PublishedProvider::published(&model.id, &published);
        app.model
            .providers
            .write()
            .await
            .add(Box::new(provider(&moved.endpoint)));
        let mut collector = ReplayCollector::default();
        let params = controlled_params(&model, None, None);
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            with_published_provider(
                Some(pin),
                run_llm_stream(app.clone(), params, &mut collector),
            ),
        )
        .await
        .unwrap();
        assert_eq!(result.err().unwrap().message, PROVIDER_CHANGED);
        assert_eq!(server.hits.load(Ordering::SeqCst), 0);
        assert_eq!(moved.hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn lagging_caps_recovery_never_reads_configuration() {
        let server = counting_server(Some("400 Bad Request")).await;
        let moved = counting_server(Some("400 Bad Request")).await;
        let app = app_with_privacy_policy(privacy_policy("custom")).await;
        let provider = |endpoint: &str| crate::providers::custom::CustomProvider {
            enabled: true,
            chat_endpoint: endpoint.to_owned(),
            enabled_models: vec!["fixture-model".into()],
            custom_models: HashMap::from([("fixture-model".into(), Default::default())]),
            ..Default::default()
        };
        app.model
            .providers
            .write()
            .await
            .add(Box::new(provider(&server.endpoint)));
        let caps = crate::global_context::refresh_caps_if_needed(&app.gcx, 0)
            .await
            .unwrap();
        let model = caps.chat_models["custom/fixture-model"].base.clone();
        app.model
            .providers
            .write()
            .await
            .add(Box::new(provider(&moved.endpoint)));
        let run = || async {
            let mut collector = ReplayCollector::default();
            run_llm_stream(
                app.clone(),
                controlled_params(&model, None, None),
                &mut collector,
            )
            .await
        };
        let defaults = refact_core::provider_types::DEFAULTS_WRITE_LOCK
            .lock()
            .await;
        let result = tokio::time::timeout(Duration::from_secs(5), run())
            .await
            .expect("recovery must not wait for configuration locks");
        assert!(result.is_err());
        assert_eq!(moved.hits.load(Ordering::SeqCst), 1);
        app.model.providers.write().await.remove("custom");
        let result = tokio::time::timeout(Duration::from_secs(5), run())
            .await
            .unwrap();
        assert_eq!(result.err().unwrap().message, MODEL_GONE);
        drop(defaults);
        assert_eq!(server.hits.load(Ordering::SeqCst), 0);
        assert_eq!(moved.hits.load(Ordering::SeqCst), 1);
    }

    /// Stamps `model` with the caps revision and the authority a publication under the
    /// committed provider gives it.
    async fn stamp_published(app: &AppState, model: &mut BaseModelRecord) {
        let registry = app.gcx.providers.read().await;
        let (instance, _) = model.id.split_once('/').unwrap();
        model.provider_caps_revision = registry.instance_caps_revision(instance);
        model.provider_model_authority = registry
            .model_authority(instance, crate::caps::provider_model_id(model))
            .map(|authority| authority.digest());
    }

    fn xai_oauth_app_model(epoch: u64, caps_revision: Option<u64>) -> BaseModelRecord {
        let mut model = model_record("xai_oauth");
        model.provider_caps_revision = caps_revision;
        model.extra_headers.insert(
            crate::providers::oauth_refresh::OAUTH_AUTH_EPOCH_HEADER.into(),
            epoch.to_string(),
        );
        model.extra_headers.insert(
            crate::caps::caps::MODEL_BASE_PROVIDER_HEADER.into(),
            "xai_oauth".into(),
        );
        model
    }

    async fn xai_oauth_app() -> (AppState, BaseModelRecord) {
        let app = app_with_privacy_policy(privacy_policy("xai_oauth")).await;
        let mut provider = XAIOAuthProvider::default();
        provider.enabled = true;
        provider.oauth_tokens.access_token = "prepared-access".into();
        provider.oauth_tokens.expires_at = i64::MAX;
        provider.enabled_models.push("model".into());
        let mut registry = app.gcx.providers.write().await;
        registry.add(Box::new(provider));
        let mut model = xai_oauth_app_model(
            registry.auth_epoch("xai_oauth").unwrap(),
            registry.instance_caps_revision("xai_oauth"),
        );
        // Stamped as a publication under the committed provider would stamp it.
        model.provider_model_authority = registry
            .model_authority("xai_oauth", "model")
            .map(|authority| authority.digest());
        drop(registry);
        (app, model)
    }

    #[tokio::test]
    async fn a_draft_pin_keeps_a_same_account_rotation_and_sends_the_newest_bearer() {
        let (app, model) = xai_oauth_app().await;
        let authority = &app.gcx.provider_dispatch_authority;
        // A confirmed draft pins its model's authority and the account its record was
        // projected under.
        let account = crate::providers::oauth_refresh::model_oauth_auth_epoch(&model);
        let pin = PublishedProvider::current(&authority.snapshot(), &model).with_account(account);
        assert!(pin.account().is_some());
        let (send, mut entry, release, mut attempts) = held_send(&app, &model, Some(pin.clone()));
        let _release_on_failure = release.clone().drop_guard();
        entry
            .recv()
            .await
            .expect("the send must reach wire preparation");
        rotate_xai_bearer(&app, "rotated-access").await;
        assert!(
            pin.account_current(authority),
            "a same-account rotation keeps the account"
        );
        release.cancel();
        let (request, respond) = attempts
            .recv()
            .await
            .expect("a same-account rotation must not refuse a confirmed draft");
        assert_eq!(
            request.headers()[reqwest::header::AUTHORIZATION],
            "Bearer rotated-access"
        );
        let _ = respond.send(provider_attempt_response(reqwest::StatusCode::BAD_REQUEST));
        assert!(send.await.unwrap().is_err());
        assert!(attempts.recv().await.is_none());
    }

    #[tokio::test]
    async fn a_static_key_draft_pin_survives_a_provider_wide_epoch_advance() {
        let app = custom_provider_app(&custom_provider_yaml("model", &[("model", 8192)])).await;
        let published = app.gcx.published_chat_caps.load_full().unwrap();
        let model = published.caps.chat_models["custom/model"].base.clone();
        // A static-key record carries no account: its credential is in its authority.
        let account = crate::providers::oauth_refresh::model_oauth_auth_epoch(&model);
        assert_eq!(account, None);
        let pin = PublishedProvider::published(&model.id, &published).with_account(account);
        let (send, mut entry, release, mut attempts) = held_send(&app, &model, Some(pin));
        let _release_on_failure = release.clone().drop_guard();
        entry
            .recv()
            .await
            .expect("the send must reach wire preparation");
        // The provider-wide epoch advances without touching the model's authority.
        {
            let mut registry = app.gcx.providers.write().await;
            let unchanged = registry.model_authority("custom", "model");
            registry.advance_auth_epoch("custom");
            assert_eq!(registry.model_authority("custom", "model"), unchanged);
        }
        release.cancel();
        let (_, respond) = attempts
            .recv()
            .await
            .expect("an unrelated epoch advance refused a static-key draft");
        let _ = respond.send(provider_attempt_response(reqwest::StatusCode::BAD_REQUEST));
        assert!(send.await.unwrap().is_err());
        assert!(attempts.recv().await.is_none());
    }

    #[tokio::test]
    async fn an_expired_oauth_bearer_is_never_sent_even_unchanged() {
        let (app, model) = xai_oauth_app().await;
        let (send, mut entry, release, mut attempts) = held_send(&app, &model, None);
        let _release_on_failure = release.clone().drop_guard();
        entry
            .recv()
            .await
            .expect("the send must reach wire preparation");
        {
            let mut registry = app.gcx.providers.write().await;
            let mut rotation = registry
                .get_mut_for_oauth_rotation("xai_oauth", true)
                .unwrap();
            rotation
                .as_any_mut()
                .downcast_mut::<XAIOAuthProvider>()
                .unwrap()
                .oauth_tokens
                .expires_at = 1;
        }
        release.cancel();
        let error = assert_refused(send, &mut attempts).await;
        assert!(
            error.message.contains("OAuth credentials"),
            "{}",
            error.message
        );
        assert!(
            attempts.recv().await.is_none(),
            "an expired bearer reached the provider"
        );
    }

    #[tokio::test]
    async fn an_unchanged_api_key_bearer_is_sent_as_a_sensitive_header() {
        let app = custom_provider_app(&custom_provider_yaml("model", &[("model", 8192)])).await;
        let published = app.gcx.published_chat_caps.load_full().unwrap();
        let model = published.caps.chat_models["custom/model"].base.clone();
        let (hook, mut attempts) = tokio::sync::mpsc::unbounded_channel();
        let send = tokio::spawn({
            let app = app.clone();
            HTTP_ATTEMPT_HOOK.scope(hook, async move {
                let params = controlled_params(&model, None, None);
                run_llm_stream(app, params, &mut ReplayCollector::default()).await
            })
        });
        let (request, respond) = attempts
            .recv()
            .await
            .expect("the send must reach the provider");
        let authorization = &request.headers()[reqwest::header::AUTHORIZATION];
        assert_eq!(authorization, "Bearer fixture-key");
        assert!(
            authorization.is_sensitive(),
            "the adapter's bearer went out as an ordinary header"
        );
        let _ = respond.send(provider_attempt_response(reqwest::StatusCode::BAD_REQUEST));
        assert!(send.await.unwrap().is_err());
        assert!(attempts.recv().await.is_none());
    }

    #[tokio::test]
    async fn an_unrelated_edit_of_an_oauth_provider_keeps_its_prepared_send() {
        let (app, model) = xai_oauth_app().await;
        let (send, mut entry, release, mut attempts) = held_send(&app, &model, None);
        let _release_on_failure = release.clone().drop_guard();
        entry
            .recv()
            .await
            .expect("the send must reach wire preparation");
        {
            let mut registry = app.gcx.providers.write().await;
            let mut edit = registry.get_mut("xai_oauth").unwrap();
            edit.add_custom_model("unrelated".into(), Default::default());
        }
        release.cancel();
        let (request, respond) = attempts
            .recv()
            .await
            .expect("an unrelated provider edit must not refuse the prepared send");
        assert_eq!(
            request.headers()[reqwest::header::AUTHORIZATION],
            "Bearer prepared-access"
        );
        let _ = respond.send(provider_attempt_response(reqwest::StatusCode::BAD_REQUEST));
        assert!(send.await.unwrap().is_err());
        assert!(attempts.recv().await.is_none());
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn codex_never_opens_a_socket_when_the_committed_bearer_is_unusable() {
        use crate::providers::openai_codex::{OpenAICodexProvider, CODEX_WEBSOCKET_ENDPOINT_HEADER};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let app = app_with_privacy_policy(privacy_policy("openai_codex")).await;
        let mut provider = OpenAICodexProvider::default();
        provider.oauth_tokens.access_token = "prepared-access".into();
        provider.oauth_tokens.expires_at = i64::MAX;
        provider.enabled_models.push("model".into());
        let epoch = {
            let mut registry = app.gcx.providers.write().await;
            registry.add(Box::new(provider));
            registry.auth_epoch("openai_codex").unwrap()
        };
        let mut model = model_record("openai_codex");
        model.endpoint = "https://chatgpt.com/backend-api/codex/responses".into();
        model.wire_format = WireFormat::OpenaiResponses;
        model.extra_headers.insert(
            crate::providers::oauth_refresh::OAUTH_AUTH_EPOCH_HEADER.into(),
            epoch.to_string(),
        );
        model.extra_headers.insert(
            CODEX_WEBSOCKET_ENDPOINT_HEADER.into(),
            format!("ws://{}/codex/responses", listener.local_addr().unwrap()),
        );
        let (entered, mut entry) = tokio::sync::mpsc::unbounded_channel();
        let release = tokio_util::sync::CancellationToken::new();
        let _release_on_failure = release.clone().drop_guard();
        let send = tokio::spawn({
            let app = app.clone();
            let gate = (entered, release.clone());
            WIRE_PREPARATION_GATE.scope(gate, async move {
                let mut params = controlled_params(&model, None, None);
                params.allow_websocket = true;
                let mut collector = ReplayCollector::default();
                run_llm_stream_with_prepare_started(app, params, &mut collector, None, None, None)
                    .await
            })
        });
        entry
            .recv()
            .await
            .expect("the send must reach wire preparation");
        {
            let mut registry = app.gcx.providers.write().await;
            let mut rotation = registry
                .get_mut_for_oauth_rotation("openai_codex", true)
                .unwrap();
            let tokens = &mut rotation
                .as_any_mut()
                .downcast_mut::<OpenAICodexProvider>()
                .unwrap()
                .oauth_tokens;
            tokens.access_token = "rotated-access".into();
            tokens.expires_at = 1;
        }
        release.cancel();
        assert!(send.await.unwrap().is_err());
        assert!(
            futures::poll!(Box::pin(listener.accept())).is_pending(),
            "a handshake went out"
        );
    }

    fn provider_attempt_response(status: reqwest::StatusCode) -> reqwest::Response {
        use reqwest::ResponseBuilderExt;
        tokio_tungstenite::tungstenite::http::Response::builder()
            .status(status)
            .url(reqwest::Url::parse("https://provider.invalid/").unwrap())
            .body("provider fixture")
            .unwrap()
            .into()
    }

    #[tokio::test]
    async fn toggling_another_model_keeps_a_prepared_send_but_disabling_its_model_refuses_it() {
        let app = app_with_privacy_policy(privacy_policy("custom")).await;
        let providers = app.gcx.config_dir.join("providers.d");
        std::fs::create_dir_all(&providers).unwrap();
        std::fs::write(
            providers.join("custom.yaml"),
            "enabled: true\nchat_endpoint: https://provider.invalid/v1/chat/completions\n\
             api_key: fixture-key\nenabled_models: [model, other]\n\
             custom_models:\n  model: {n_ctx: 8192}\n  other: {n_ctx: 8192}\n",
        )
        .unwrap();
        crate::providers::http::ensure_provider_for_model_management(app.gcx.clone(), "custom")
            .await
            .unwrap();
        for (toggled, delivered) in [("other", true), ("model", false)] {
            let mut model = model_record("custom");
            model.endpoint = "https://provider.invalid/v1/chat/completions".into();
            // A subchat's record of the current publication.
            stamp_published(&app, &mut model).await;
            let (entered, mut entry) = tokio::sync::mpsc::unbounded_channel();
            let release = tokio_util::sync::CancellationToken::new();
            let _release_on_failure = release.clone().drop_guard();
            let (hook, mut attempts) = tokio::sync::mpsc::unbounded_channel();
            let send = tokio::spawn({
                let app = app.clone();
                let gate = (entered, release.clone());
                HTTP_ATTEMPT_HOOK.scope(
                    hook,
                    WIRE_PREPARATION_GATE.scope(gate, async move {
                        let params = controlled_params(&model, None, None);
                        run_llm_stream(app, params, &mut ReplayCollector::default()).await
                    }),
                )
            });
            entry
                .recv()
                .await
                .expect("the send must reach wire preparation");
            crate::providers::http::set_provider_model_enabled(
                app.gcx.clone(),
                "custom",
                toggled,
                false,
            )
            .await
            .unwrap();
            release.cancel();
            if delivered {
                let (request, respond) = attempts
                    .recv()
                    .await
                    .expect("disabling another model must not refuse the prepared send");
                assert_eq!(request.url().host_str(), Some("provider.invalid"));
                let _ = respond.send(provider_attempt_response(reqwest::StatusCode::BAD_REQUEST));
                assert!(send.await.unwrap().is_err());
            } else {
                assert_refused(send, &mut attempts).await;
            }
            assert!(
                attempts.recv().await.is_none(),
                "{toggled}: unexpected provider send"
            );
        }
    }

    #[tokio::test]
    async fn oauth_rotation_after_preparation_sends_once_with_the_current_credential() {
        for same_identity in [true, false] {
            let app = app_with_privacy_policy(privacy_policy("xai_oauth")).await;
            let mut provider = XAIOAuthProvider::default();
            provider.enabled = true;
            provider.oauth_tokens.access_token = "prepared-access".into();
            provider.oauth_tokens.expires_at = i64::MAX;
            provider.enabled_models.push("model".into());
            let (epoch, caps_revision) = {
                let mut registry = app.gcx.providers.write().await;
                registry.add(Box::new(provider));
                (
                    registry.auth_epoch("xai_oauth").unwrap(),
                    registry.instance_caps_revision("xai_oauth"),
                )
            };
            let mut model = model_record("xai_oauth");
            model.provider_caps_revision = caps_revision;
            model.extra_headers.insert(
                crate::providers::oauth_refresh::OAUTH_AUTH_EPOCH_HEADER.into(),
                epoch.to_string(),
            );
            model.extra_headers.insert(
                crate::caps::caps::MODEL_BASE_PROVIDER_HEADER.into(),
                "xai_oauth".into(),
            );
            stamp_published(&app, &mut model).await;
            let (entered, mut entry) = tokio::sync::mpsc::unbounded_channel();
            let release = tokio_util::sync::CancellationToken::new();
            let _release_on_failure = release.clone().drop_guard();
            let (hook, mut attempts) = tokio::sync::mpsc::unbounded_channel();
            let send = tokio::spawn({
                let app = app.clone();
                let gate = (entered, release.clone());
                HTTP_ATTEMPT_HOOK.scope(
                    hook,
                    WIRE_PREPARATION_GATE.scope(gate, async move {
                        let params = controlled_params(&model, None, None);
                        run_llm_stream(app, params, &mut ReplayCollector::default()).await
                    }),
                )
            });
            entry
                .recv()
                .await
                .expect("the send must reach wire preparation");
            {
                let mut registry = app.gcx.providers.write().await;
                let mut rotation = registry
                    .get_mut_for_oauth_rotation("xai_oauth", same_identity)
                    .unwrap();
                rotation
                    .as_any_mut()
                    .downcast_mut::<XAIOAuthProvider>()
                    .unwrap()
                    .oauth_tokens
                    .access_token = "rotated-access".into();
            }
            release.cancel();
            if same_identity {
                let (request, respond) = attempts
                    .recv()
                    .await
                    .expect("a same-identity rotation must not refuse the prepared send");
                assert_eq!(
                    request.headers()[reqwest::header::AUTHORIZATION],
                    "Bearer rotated-access"
                );
                assert!(request.headers()[reqwest::header::AUTHORIZATION].is_sensitive());
                let _ = respond.send(provider_attempt_response(reqwest::StatusCode::BAD_REQUEST));
                assert!(send.await.unwrap().is_err());
            } else {
                assert_refused(send, &mut attempts).await;
            }
            assert!(
                attempts.recv().await.is_none(),
                "same identity {same_identity}: extra send"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn codex_rotation_before_websocket_handoff_uses_a_socket_for_the_current_credential() {
        use crate::providers::openai_codex::{OpenAICodexProvider, CODEX_WEBSOCKET_ENDPOINT_HEADER};
        for same_identity in [true, false] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let app = app_with_privacy_policy(privacy_policy("openai_codex")).await;
            let mut provider = OpenAICodexProvider::default();
            provider.oauth_tokens.access_token = "prepared-access".into();
            provider.oauth_tokens.expires_at = i64::MAX;
            provider.enabled_models.push("model".into());
            let epoch = {
                let mut registry = app.gcx.providers.write().await;
                registry.add(Box::new(provider));
                registry.auth_epoch("openai_codex").unwrap()
            };
            let mut model = model_record("openai_codex");
            model.endpoint = "https://chatgpt.com/backend-api/codex/responses".into();
            model.wire_format = WireFormat::OpenaiResponses;
            model.extra_headers.insert(
                crate::providers::oauth_refresh::OAUTH_AUTH_EPOCH_HEADER.into(),
                epoch.to_string(),
            );
            model.extra_headers.insert(
                CODEX_WEBSOCKET_ENDPOINT_HEADER.into(),
                format!("ws://{}/codex/responses", listener.local_addr().unwrap()),
            );
            let (entered, mut entry) = tokio::sync::mpsc::unbounded_channel();
            let release = tokio_util::sync::CancellationToken::new();
            let _release_on_failure = release.clone().drop_guard();
            let (hook, mut attempts) = tokio::sync::mpsc::unbounded_channel();
            let send = tokio::spawn({
                let app = app.clone();
                let gate = (entered, release.clone());
                HTTP_ATTEMPT_HOOK.scope(
                    hook,
                    WIRE_PREPARATION_GATE.scope(gate, async move {
                        let mut params = controlled_params(&model, None, None);
                        params.allow_websocket = true;
                        let mut collector = ReplayCollector::default();
                        run_llm_stream_with_prepare_started(
                            app,
                            params,
                            &mut collector,
                            None,
                            None,
                            None,
                        )
                        .await
                    }),
                )
            });
            entry
                .recv()
                .await
                .expect("the send must reach wire preparation");
            {
                let mut registry = app.gcx.providers.write().await;
                let mut rotation = registry
                    .get_mut_for_oauth_rotation("openai_codex", same_identity)
                    .unwrap();
                rotation
                    .as_any_mut()
                    .downcast_mut::<OpenAICodexProvider>()
                    .unwrap()
                    .oauth_tokens
                    .access_token = "rotated-access".into();
            }
            release.cancel();
            if same_identity {
                let authorization = Arc::new(std::sync::Mutex::new(None));
                let (socket, _) = tokio::time::timeout(CODEX_WS_TEST_TIMEOUT, listener.accept())
                    .await
                    .expect("a same-identity rotation must not refuse the WebSocket handoff")
                    .unwrap();
                let captured = authorization.clone();
                let mut websocket = tokio_tungstenite::accept_hdr_async(
                    socket,
                    move |request: &tokio_tungstenite::tungstenite::handshake::server::Request,
                          response| {
                        *captured.lock().unwrap() = request
                            .headers()
                            .get("authorization")
                            .map(|value| value.to_str().unwrap().to_owned());
                        Ok(response)
                    },
                )
                .await
                .unwrap();
                assert_eq!(
                    authorization.lock().unwrap().as_deref(),
                    Some("Bearer rotated-access")
                );
                codex_ws_test_begin(&mut websocket).await;
                codex_ws_test_complete(&mut websocket, "main", 1).await;
                assert!(send.await.unwrap().is_ok());
            } else {
                assert!(send.await.unwrap().is_err());
            }
            assert!(futures::poll!(Box::pin(listener.accept())).is_pending());
            assert!(attempts.recv().await.is_none(), "no HTTP fallback send");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_public_sends_releases_all_saturated_wire_slots() {
        let app = app_with_privacy_policy(privacy_policy("wire-fixture")).await;
        let mut model = model_record("wire-fixture");
        model.endpoint = "https://provider.invalid/".into();
        let (entered, mut entry) = tokio::sync::mpsc::unbounded_channel();
        let escape = tokio_util::sync::CancellationToken::new();
        let _escape_on_failure = escape.clone().drop_guard();
        let mut jobs = Vec::new();
        for _ in 0..4 {
            let flag = Arc::new(AtomicBool::new(false));
            let token = tokio_util::sync::CancellationToken::new();
            let params = controlled_params(&model, None, Some((flag.clone(), token.clone())));
            let app = app.clone();
            let job = tokio::spawn(
                WIRE_PREPARATION_GATE.scope((entered.clone(), escape.clone()), async move {
                    run_llm_stream(app, params, &mut ReplayCollector::default()).await
                }),
            );
            jobs.push((job, flag, token));
        }
        for _ in 0..4 {
            entry.recv().await.unwrap();
        }
        assert_eq!(WIRE_PREPARATION_SLOTS.available_permits(), 0);
        let (handoff, mut attempts) = tokio::sync::mpsc::unbounded_channel();
        let mut fifth = tokio::spawn(HTTP_ATTEMPT_HOOK.scope(handoff, async move {
            run_llm_stream(
                app,
                controlled_params(&model, None, None),
                &mut ReplayCollector::default(),
            )
            .await
        }));
        assert!(futures::poll!(&mut fifth).is_pending());
        for (_, flag, token) in &jobs {
            flag.store(true, Ordering::Release);
            token.cancel();
        }
        for (job, _, _) in jobs {
            assert_eq!(
                job.await.unwrap().err().unwrap().message,
                ABORT_ERROR_MESSAGE
            );
        }
        let attempt = tokio::time::timeout(Duration::from_secs(1), attempts.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(attempt.0.url().host_str(), Some("provider.invalid"));
        fifth.abort();
        let _ = fifth.await;
    }

    #[tokio::test(start_paused = true)]
    async fn live_stream_deadlines_extend_and_shorten_without_resetting_elapsed_time() {
        let (settings, rx) =
            tokio::sync::watch::channel((Duration::from_secs(20), Duration::from_secs(10)));
        let mut deadlines = StreamDeadlines::new(rx);
        tokio::time::advance(Duration::from_secs(8)).await;
        settings.send_replace((Duration::from_secs(20), Duration::from_secs(15)));
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(futures::poll!(Box::pin(deadlines.expired())).is_pending());
        settings.send_replace((Duration::from_secs(20), Duration::from_secs(11)));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(!deadlines.expired().await);
    }

    #[tokio::test(start_paused = true)]
    async fn codex_receive_delivers_worker_activity_without_advancing_clock() {
        let (result, outcome) = tokio::sync::oneshot::channel();
        let (events, events_rx) = tokio::sync::mpsc::channel(CODEX_WS_EVENT_CAPACITY);
        let activity = Arc::new(tokio::sync::Notify::new());
        let observed = Arc::new(AtomicBool::new(false));
        let mut collector = ReplayCollector {
            activity: Some(observed.clone()),
            ..Default::default()
        };
        let mut worker = CodexWebSocketCollector {
            activity: Some(activity.clone()),
            events: Some(events),
            ..Default::default()
        };
        let params = controlled_params(&model_record("test"), None, None);
        let mut partial = false;
        let receiving = receive_codex_worker_events(
            &params,
            outcome,
            events_rx,
            &activity,
            &mut collector,
            &mut partial,
        );
        tokio::pin!(receiving);
        let started = tokio::time::Instant::now();
        assert!(futures::poll!(&mut receiving).is_pending());
        worker.on_activity();
        worker.on_activity();
        assert!(futures::poll!(&mut receiving).is_pending());
        assert!(observed.swap(false, Ordering::SeqCst));
        assert!(futures::poll!(&mut receiving).is_pending());
        assert!(!observed.load(Ordering::SeqCst));
        assert!(result.send(Ok(Vec::new())).is_ok());
        assert!(receiving.await.unwrap().is_empty());
        assert_eq!(tokio::time::Instant::now(), started);
    }

    #[test]
    fn activity_crosses_partial_collector_but_is_never_replayed_as_fresh_progress() {
        let activity = Arc::new(AtomicBool::new(false));
        let mut replay = ReplayCollector {
            activity: Some(activity.clone()),
            ..Default::default()
        };
        let mut partial = false;
        {
            let mut collector = PartialOutputCollector {
                collector: &mut replay,
                partial_output_emitted: &mut partial,
                made_progress: false,
            };
            process_activity_fixture(
                r#"{"type":"response.reasoning.delta","delta":"PRIVATE"}"#,
                &mut collector,
            );
            assert!(!collector.made_progress);
        }
        assert!(activity.swap(false, Ordering::SeqCst));
        assert!(!partial);
        assert!(replay.events.is_empty());
        let replay_activity = Arc::new(AtomicBool::new(false));
        let mut recipient = ReplayCollector {
            activity: Some(replay_activity.clone()),
            ..Default::default()
        };
        replay.replay(&mut recipient);
        assert!(!replay_activity.load(Ordering::SeqCst));
        for chunk in [
            r#"{"type":"response.reasoning.delta","delta":""}"#,
            r#"{"type":"response.reasoning.delta","delta":42}"#,
        ] {
            process_activity_fixture(chunk, &mut recipient);
            assert!(!replay_activity.load(Ordering::SeqCst));
        }
        process_activity_fixture(r#"{"type":"keepalive"}"#, &mut recipient);
        assert!(replay_activity.load(Ordering::SeqCst));
        assert!(recipient.events.is_empty());
    }

    pub(super) fn privacy_policy(allowed_provider: &str) -> PrivacyPolicy {
        PrivacyPolicy {
            blocked: Vec::new(),
            zones: vec![
                Zone {
                    name: "secrets".to_string(),
                    patterns: vec![".env*".to_string()],
                    send_to: vec![allowed_provider.to_string()],
                },
                Zone {
                    name: "normal".to_string(),
                    patterns: vec!["*".to_string()],
                    send_to: vec!["*".to_string()],
                },
            ],
            ..Default::default()
        }
    }

    pub(super) fn request_with_secret() -> LlmRequest {
        LlmRequest::new(
            "model".into(),
            vec![
                super::versioned_settings_tests::guarded_context_file(),
                ChatMessage::new("user".into(), "hello".into()),
            ],
        )
    }

    pub(super) fn model_record(provider: &str) -> BaseModelRecord {
        BaseModelRecord {
            id: format!("{provider}/model"),
            name: "model".to_string(),
            endpoint: "https://example.com/v1/chat/completions".to_string(),
            wire_format: WireFormat::OpenaiChatCompletions,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn litellm_response_sample_is_bound_to_the_actual_request_identity() {
        use crate::providers::traits::ProviderTrait;
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let provider = crate::providers::litellm::LiteLLMProvider {
            endpoint: "https://proxy.example/gateway".to_string(),
            api_key: "inference-secret".to_string(),
            enabled: true,
            ..Default::default()
        };
        gcx.providers.write().await.add(Box::new(
            crate::providers::instance::ProviderInstance::new(
                "litellm_work",
                "litellm",
                "Work",
                Box::new(provider.clone()),
            ),
        ));
        let mut model = model_record("litellm_work");
        model.api_key = "inference-secret".into();
        model.extra_headers.insert(
            crate::caps::caps::MODEL_BASE_PROVIDER_HEADER.to_string(),
            "litellm".to_string(),
        );
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("x-ratelimit-remaining-tokens", "12".parse().unwrap());
        let fingerprint = crate::providers::litellm_observed::identity(
            &provider.endpoint,
            "inference-secret",
            &HashMap::new(),
        );
        let url = provider.build_runtime().unwrap().chat_endpoint;
        capture_litellm_response_headers(&app, &model, &url, "wrong-secret", &headers).await;
        assert!(crate::providers::litellm_observed::get(
            &gcx.config_dir,
            "litellm_work",
            &fingerprint
        )
        .is_none());
        capture_litellm_response_headers(
            &app,
            &model,
            "https://other.example/v1/chat/completions",
            "inference-secret",
            &headers,
        )
        .await;
        assert!(crate::providers::litellm_observed::get(
            &gcx.config_dir,
            "litellm_work",
            &fingerprint
        )
        .is_none());
        capture_litellm_response_headers(&app, &model, &url, "inference-secret", &headers).await;
        assert_eq!(
            crate::providers::litellm_observed::get(&gcx.config_dir, "litellm_work", &fingerprint)
                .unwrap()
                .tokens_remaining,
            Some(12)
        );
        let mut changed = provider;
        changed.api_key = "new-secret".to_string();
        gcx.providers.write().await.add(Box::new(
            crate::providers::instance::ProviderInstance::new(
                "litellm_work",
                "litellm",
                "Work",
                Box::new(changed),
            ),
        ));
        headers.insert("x-ratelimit-remaining-tokens", "99".parse().unwrap());
        let mut current = model.clone();
        current.api_key = "new-secret".into();
        capture_litellm_response_headers(&app, &current, &url, "inference-secret", &headers).await;
        assert_eq!(
            crate::providers::litellm_observed::get(&gcx.config_dir, "litellm_work", &fingerprint)
                .unwrap()
                .tokens_remaining,
            Some(12)
        );
    }

    pub(super) fn adapter_settings(model: &BaseModelRecord) -> AdapterSettings {
        AdapterSettings {
            api_key: String::new(),
            auth_token: String::new(),
            endpoint: model.endpoint.clone(),
            extra_headers: HashMap::new(),
            model_name: model.name.clone(),
            supports_tools: false,
            supports_reasoning: false,
            reasoning_type: None,
            supports_temperature: true,
            supports_max_completion_tokens: false,
            eof_is_done: false,
            native_web_search_enabled: false,
            supports_cache_control: false,
        }
    }

    #[test]
    fn litellm_identity_supports_named_provider_instances() {
        let direct = model_record("litellm");
        let mut named = model_record("company-gateway");
        named.extra_headers.insert(
            crate::caps::caps::MODEL_BASE_PROVIDER_HEADER.to_string(),
            "litellm".to_string(),
        );

        assert!(is_litellm_model(&direct));
        assert!(is_litellm_model(&named));
        assert!(!is_litellm_model(&model_record("custom")));
    }

    pub(super) async fn app_with_privacy_policy(policy: PrivacyPolicy) -> AppState {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.privacy_policy_load.write().unwrap() = PolicyLoad {
            policy: Arc::new(policy),
            error: None,
            source_paths: Vec::new(),
            ..Default::default()
        };
        crate::privacy::publish_test_filename_inputs(&gcx);
        AppState::from_gcx(gcx).await
    }

    #[tokio::test]
    async fn privacy_gate_allows_provider_through_build_http() {
        let app = app_with_privacy_policy(privacy_policy("trusted")).await;
        let model = model_record("trusted");

        let parts = build_audited_secondary_http(
            &app.gcx,
            &request_with_secret(),
            &model,
            get_adapter(model.wire_format),
            &adapter_settings(&model),
        )
        .unwrap();

        assert_eq!(parts.url, model.endpoint);
        assert_eq!(parts.body["model"], model.name);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn command_credential_retries_once_after_unauthorized() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let provider_id = "custom_helper";
        crate::providers::credential::invalidate(provider_id);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for (expected_token, status, body) in [
                ("1", "401 Unauthorized", ""),
                (
                    "2",
                    "200 OK",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                ),
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let count = socket.read(&mut chunk).await.unwrap();
                    if count == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..count]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
                assert!(request.contains(&format!("authorization: bearer {expected_token}")));
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let count = dir.path().join("token-count");
        let helper = format!(
            "n=$(cat '{}' 2>/dev/null || echo 0); n=$((n+1)); echo $n > '{}'; echo $n",
            count.display(),
            count.display()
        );
        let mut model = model_record(provider_id);
        model.endpoint = format!("http://{address}/v1/chat/completions");
        model.credential = Some(CredentialSpec::Command {
            command: "sh".to_string(),
            args: vec!["-c".to_string(), helper],
            timeout_ms: DEFAULT_CREDENTIAL_TIMEOUT_MS,
            refresh_interval_ms: DEFAULT_CREDENTIAL_REFRESH_INTERVAL_MS,
            cwd: None,
            env_passthrough: Vec::new(),
        });
        let params = StreamRunParams {
            llm_request: LlmRequest::new(
                model.id.clone(),
                vec![ChatMessage::new("user".to_string(), "hello".to_string())],
            ),
            model_rec: model,
            chat_id: None,
            allow_websocket: false,
            abort_flag: None,
            abort_token: None,
            supports_tools: false,
            supports_reasoning: false,
            reasoning_type: None,
            supports_temperature: true,
            recovery_budget: None,
            goal_run: None,
        };
        let app = app_with_privacy_policy(privacy_policy(provider_id)).await;
        let mut collector = ReplayCollector::default();

        let result = run_llm_stream(app, params, &mut collector).await.unwrap();
        match result {
            LlmStreamOutcome::Choices(choices) => assert_eq!(choices[0].content, "ok"),
            LlmStreamOutcome::PausedForCacheGuard => panic!("unexpected cache guard pause"),
        }
        server.await.unwrap();
        crate::providers::credential::invalidate(provider_id);
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn http_rate_limit_surfaces_promptly_and_the_next_send_still_reaches_the_provider() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let provider_id = "rate-limit-test-provider";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server_hits = hits.clone();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                server_hits.fetch_add(1, Ordering::SeqCst);
                let mut request = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let count = socket.read(&mut chunk).await.unwrap();
                    if count == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..count]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let body = r#"{"error":{"message":"rate limit"}}"#;
                let response = format!(
                    "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 60\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let mut model = model_record(provider_id);
        model.api_key = "credential-for-rate-limit-test".to_string();
        model.endpoint = format!("http://{address}/v1/chat/completions");
        let params = || StreamRunParams {
            llm_request: LlmRequest::new(
                format!("{provider_id}/model"),
                vec![ChatMessage::new("user".to_string(), "hello".to_string())],
            ),
            model_rec: model.clone(),
            chat_id: None,
            allow_websocket: false,
            abort_flag: None,
            abort_token: None,
            supports_tools: false,
            supports_reasoning: false,
            reasoning_type: None,
            supports_temperature: true,
            recovery_budget: None,
            goal_run: None,
        };
        let app = app_with_privacy_policy(privacy_policy(provider_id)).await;
        struct RestoreSettings(crate::runtime_settings::TrajectoryRuntimeSettings);
        impl Drop for RestoreSettings {
            fn drop(&mut self) {
                crate::runtime_settings::install_startup(self.0.clone());
            }
        }
        let _settings = RestoreSettings(crate::runtime_settings::current());
        crate::runtime_settings::install_startup(
            crate::runtime_settings::TrajectoryRuntimeSettings::default(),
        );
        let mut collector = ReplayCollector::default();
        for _ in 0..2 {
            let result = tokio::time::timeout(
                Duration::from_secs(10),
                run_llm_stream(app.clone(), params(), &mut collector),
            )
            .await
            .expect("a rate-limited request must surface without waiting for Retry-After");
            let error = match result {
                Ok(_) => panic!("rate-limited request unexpectedly succeeded"),
                Err(error) => error,
            };
            assert!(error.message.contains("429"), "{}", error.message);
        }
        server.await.unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn websocket_endpoint_requires_codex_backend_and_internal_marker() {
        let mut model = BaseModelRecord {
            id: "openai_codex/gpt-5.6-codex".to_string(),
            endpoint: "https://chatgpt.com/backend-api/codex/responses".to_string(),
            ..Default::default()
        };

        assert!(openai_codex_websocket_endpoint(&model).is_none());

        model.extra_headers.insert(
            crate::providers::openai_codex::CODEX_WEBSOCKET_ENDPOINT_HEADER.to_string(),
            "wss://chatgpt.com/backend-api/codex/responses".to_string(),
        );
        assert_eq!(
            openai_codex_websocket_endpoint(&model),
            Some("wss://chatgpt.com/backend-api/codex/responses")
        );

        model.endpoint = "https://api.openai.com/v1/responses".to_string();
        assert!(openai_codex_websocket_endpoint(&model).is_none());

        model.endpoint = "https://chatgpt.com/backend-api/codex/responses".to_string();
        model.id = "openai/gpt-5.6-codex".to_string();
        assert!(openai_codex_websocket_endpoint(&model).is_none());
    }

    #[test]
    fn claude_code_instance_id_accepts_base_and_named_instances() {
        let model = |provider_name: &str, base_provider: &str| {
            let mut model = BaseModelRecord {
                id: format!("{provider_name}/claude-sonnet-4"),
                wire_format: crate::llm::WireFormat::AnthropicMessages,
                ..Default::default()
            };
            model.extra_headers.insert(
                crate::caps::caps::MODEL_BASE_PROVIDER_HEADER.to_string(),
                base_provider.to_string(),
            );
            model
        };
        let base = BaseModelRecord {
            id: "claude_code/claude-sonnet-4".to_string(),
            wire_format: crate::llm::WireFormat::AnthropicMessages,
            ..Default::default()
        };
        let named = model("work", "claude_code");
        let hyphenated = model("claude-code-work", "claude_code");
        let plain_anthropic = BaseModelRecord {
            id: "anthropic/claude-sonnet-4".to_string(),
            wire_format: crate::llm::WireFormat::AnthropicMessages,
            ..Default::default()
        };

        assert_eq!(claude_code_instance_id(&base), Some("claude_code"));
        assert_eq!(claude_code_instance_id(&named), Some("work"));
        assert_eq!(
            claude_code_instance_id(&hyphenated),
            Some("claude-code-work")
        );
        assert_eq!(claude_code_instance_id(&plain_anthropic), None);
    }

    #[test]
    fn xai_oauth_instance_id_uses_model_prefix_for_configured_instance() {
        let singleton = BaseModelRecord {
            id: "xai_oauth/grok-4".to_string(),
            ..Default::default()
        };
        let mut named = BaseModelRecord {
            id: "grok-work/grok-4".to_string(),
            ..Default::default()
        };
        named.extra_headers.insert(
            crate::caps::caps::MODEL_BASE_PROVIDER_HEADER.to_string(),
            "xai_oauth".to_string(),
        );
        let plain_xai = BaseModelRecord {
            id: "xai/grok-4".to_string(),
            ..Default::default()
        };

        assert_eq!(xai_oauth_instance_id(&singleton), Some("xai_oauth"));
        assert_eq!(xai_oauth_instance_id(&named), Some("grok-work"));
        assert_eq!(xai_oauth_instance_id(&plain_xai), None);
    }

    const XAI_QUOTA_INSTANCE: &str = "grok-work";
    const XAI_QUOTA_URL: &str = "https://cli-chat-proxy.grok.com/v1/responses";

    type HeldHttpAttempt = (
        reqwest::Request,
        tokio::sync::oneshot::Sender<reqwest::Response>,
    );
    pub(super) type HttpAttemptHook = tokio::sync::mpsc::UnboundedSender<HeldHttpAttempt>;

    fn xai_quota_provider(bearer: &str) -> Box<dyn crate::providers::traits::ProviderTrait> {
        let mut provider = XAIOAuthProvider::default();
        provider.enabled = true;
        provider.oauth_tokens.access_token = bearer.into();
        provider.oauth_tokens.refresh_token = "refresh-fixture".into();
        provider.oauth_tokens.expires_at = 123;
        provider.enabled_models.push("model".into());
        Box::new(crate::providers::instance::ProviderInstance::new(
            XAI_QUOTA_INSTANCE,
            "xai_oauth",
            "Work",
            Box::new(provider),
        ))
    }

    fn xai_quota_response(url: &str, remaining: &str) -> reqwest::Response {
        use reqwest::ResponseBuilderExt;
        tokio_tungstenite::tungstenite::http::Response::builder()
            .status(reqwest::StatusCode::TOO_MANY_REQUESTS)
            .header("x-ratelimit-remaining-requests", remaining)
            .url(reqwest::Url::parse(url).unwrap())
            .body("rate limit fixture")
            .unwrap()
            .into()
    }

    fn start_xai_quota_request(
        app: &AppState,
        bearer: &str,
        destination: &str,
        header_deadline: Option<Duration>,
    ) -> (
        tokio::task::JoinHandle<Result<(reqwest::Response, Option<Instant>), LlmStreamError>>,
        tokio::sync::mpsc::UnboundedReceiver<HeldHttpAttempt>,
    ) {
        let mut model = model_record(XAI_QUOTA_INSTANCE);
        model.wire_format = WireFormat::OpenaiResponses;
        model.endpoint = XAI_QUOTA_URL.into();
        model.api_key = "not-the-effective-bearer".into();
        model.extra_headers.insert(
            crate::caps::caps::MODEL_BASE_PROVIDER_HEADER.into(),
            "xai_oauth".into(),
        );
        let mut headers = reqwest::header::HeaderMap::new();
        set_bearer_authorization_header(&mut headers, bearer).unwrap();
        let mut prepared = PreparedLlmStreamRequest {
            client: reqwest::Client::new(),
            wire_format: model.wire_format,
            adapter: get_adapter(model.wire_format),
            adapter_settings: adapter_settings(&model),
            http_parts: Arc::new(HttpParts {
                url: destination.into(),
                headers,
                body: json!({}),
            }),
            http_body: hyper::body::Bytes::from_static(b"{}"),
            request_model_id: String::new(),
            request_message_count: 0,
            fence: None,
            command_credential: None,
            snapshot_for_commit: None,
            header_deadline,
        };
        let params = controlled_params(&model, None, None);
        let app = app.clone();
        let (sender, requests) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(HTTP_ATTEMPT_HOOK.scope(sender, async move {
            send_http_stream_request(&app, &params, &mut prepared).await
        }));
        (task, requests)
    }

    async fn observed_xai_remaining(app: &AppState) -> Option<u64> {
        let registry = app.model.providers.read().await;
        let provider = registry
            .get(XAI_QUOTA_INSTANCE)?
            .as_any()
            .downcast_ref::<XAIOAuthProvider>()?;
        provider.captured_usage()?.windows.first()?.remaining
    }

    async fn next_xai_attempt(
        requests: &mut tokio::sync::mpsc::UnboundedReceiver<HeldHttpAttempt>,
    ) -> HeldHttpAttempt {
        tokio::time::timeout(Duration::from_secs(10), requests.recv())
            .await
            .expect("HTTP attempt must start")
            .expect("missing HTTP attempt")
    }

    #[tokio::test]
    async fn xai_quota_held_response_cannot_cross_rotation_aba_or_recreation() {
        for change in ["rotation", "auth ABA", "delete/recreate"] {
            let gcx = crate::global_context::tests::make_test_gcx().await;
            let app = AppState::from_gcx(gcx.clone()).await;
            gcx.providers.write().await.add(xai_quota_provider("same"));
            let (old, mut old_requests) =
                start_xai_quota_request(&app, "same", XAI_QUOTA_URL, None);
            let (_, release_old) = next_xai_attempt(&mut old_requests).await;
            let current = {
                let mut registry = gcx.providers.write().await;
                if change == "delete/recreate" {
                    registry.remove(XAI_QUOTA_INSTANCE).unwrap();
                    registry.add(xai_quota_provider("same"));
                    "same"
                } else {
                    registry
                        .get_mut(XAI_QUOTA_INSTANCE)
                        .unwrap()
                        .apply_oauth_refresh_tokens("new", "refresh-fixture", 123);
                    if change == "auth ABA" {
                        registry
                            .get_mut(XAI_QUOTA_INSTANCE)
                            .unwrap()
                            .apply_oauth_refresh_tokens("same", "refresh-fixture", 123);
                        "same"
                    } else {
                        "new"
                    }
                }
            };
            assert_eq!(observed_xai_remaining(&app).await, None, "{change}");
            let revision = gcx.providers.read().await.revision();

            let (fresh, mut requests) = start_xai_quota_request(&app, current, XAI_QUOTA_URL, None);
            let (request, release_fresh) = next_xai_attempt(&mut requests).await;
            assert_eq!(
                request.headers()[reqwest::header::AUTHORIZATION],
                format!("Bearer {current}")
            );
            assert!(release_fresh
                .send(xai_quota_response(XAI_QUOTA_URL, "42"))
                .is_ok());
            assert!(fresh.await.unwrap().unwrap_err().message.contains("429"));
            assert_eq!(observed_xai_remaining(&app).await, Some(42), "{change}");

            assert!(release_old
                .send(xai_quota_response(XAI_QUOTA_URL, "2"))
                .is_ok());
            assert!(old.await.unwrap().unwrap_err().message.contains("429"));
            assert_eq!(observed_xai_remaining(&app).await, Some(42), "{change}");
            assert_eq!(gcx.providers.read().await.revision(), revision, "{change}");
        }
    }

    #[tokio::test]
    async fn xai_quota_rejects_wrong_effective_bearer_request_or_response_destination() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        gcx.providers
            .write()
            .await
            .add(xai_quota_provider("expected"));
        let wrong_url = "https://elsewhere.example/v1/responses";
        for (bearer, request_url, response_url) in [
            ("wrong", XAI_QUOTA_URL, XAI_QUOTA_URL),
            ("expected", wrong_url, XAI_QUOTA_URL),
            ("expected", XAI_QUOTA_URL, wrong_url),
        ] {
            let (task, mut requests) = start_xai_quota_request(&app, bearer, request_url, None);
            let (_, release) = next_xai_attempt(&mut requests).await;
            assert!(release.send(xai_quota_response(response_url, "2")).is_ok());
            assert!(task.await.unwrap().unwrap_err().message.contains("429"));
            assert_eq!(observed_xai_remaining(&app).await, None);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn xai_quota_header_deadline_does_not_resend_a_timed_out_request() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        gcx.providers.write().await.add(xai_quota_provider("same"));
        let (task, mut requests) =
            start_xai_quota_request(&app, "same", XAI_QUOTA_URL, Some(Duration::from_secs(1)));
        let (_, timed_out) = next_xai_attempt(&mut requests).await;
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(task
            .await
            .unwrap()
            .unwrap_err()
            .message
            .contains("response header timeout"));
        assert!(timed_out.is_closed());
        assert!(requests.try_recv().is_err());
        assert_eq!(observed_xai_remaining(&app).await, None);
    }

    #[test]
    fn xai_429_rate_limit_header_extraction_is_strictly_allowlisted() {
        use reqwest::header::{HeaderMap, HeaderValue};

        // The response body/status do not affect extraction, so this models the
        // headers captured before a rejected 429 response body is consumed.
        let mut headers = HeaderMap::new();
        headers.insert("x-ratelimit-limit-requests", HeaderValue::from_static("60"));
        headers.insert(
            "x-ratelimit-remaining-requests",
            HeaderValue::from_static("42"),
        );
        headers.insert("x-ratelimit-reset-tokens", HeaderValue::from_static("1s"));
        headers.insert("authorization", HeaderValue::from_static("Bearer secret"));
        headers.insert("set-cookie", HeaderValue::from_static("credential=secret"));
        headers.insert(
            "x-ratelimit-limit-tokens",
            HeaderValue::from_bytes(&[0xff]).unwrap(),
        );

        assert_eq!(
            xai_rate_limit_headers(&headers),
            HashMap::from([
                ("x-ratelimit-limit-requests".to_string(), "60".to_string()),
                (
                    "x-ratelimit-remaining-requests".to_string(),
                    "42".to_string(),
                ),
                ("x-ratelimit-reset-tokens".to_string(), "1s".to_string()),
            ])
        );
    }

    #[test]
    fn openai_codex_instance_id_accepts_singleton_and_arbitrary_alias() {
        let singleton = BaseModelRecord {
            id: "openai_codex/gpt-5.6-codex".to_string(),
            endpoint: "https://chatgpt.com/backend-api/codex/responses".to_string(),
            ..Default::default()
        };
        let mut alias = BaseModelRecord {
            id: "codex-prod/gpt-5.6-codex".to_string(),
            endpoint: "https://chatgpt.com/backend-api/codex/responses".to_string(),
            ..Default::default()
        };
        alias.extra_headers.insert(
            crate::caps::caps::MODEL_BASE_PROVIDER_HEADER.to_string(),
            "openai_codex".to_string(),
        );

        assert_eq!(openai_codex_instance_id(&singleton), Some("openai_codex"));
        assert_eq!(openai_codex_instance_id(&alias), Some("codex-prod"));
    }

    #[test]
    fn llm_http_header_deadline_defaults_to_120s_for_every_remote_provider() {
        for id in [
            "openai/model",
            "anthropic/model",
            "ollama/model",
            "custom/model",
        ] {
            let model = BaseModelRecord {
                id: id.to_owned(),
                ..Default::default()
            };
            assert_eq!(
                llm_http_header_deadline(&model, "https://provider.invalid/v1"),
                Some(Duration::from_secs(120))
            );
            for endpoint in ["http://127.0.0.2:9", "http://[::1]:9", "http://localhost:9"] {
                assert_eq!(llm_http_header_deadline(&model, endpoint), None);
            }
        }
    }

    #[test]
    fn websocket_create_message_wraps_responses_body() {
        let body = json!({
            "model": "gpt-5.6-codex",
            "stream": true,
            "input": []
        });

        let message = build_openai_codex_websocket_message(&body);

        assert_eq!(message["type"], json!("response.create"));
        assert_eq!(message["model"], json!("gpt-5.6-codex"));
        assert_eq!(message["stream"], json!(true));
    }

    #[test]
    fn websocket_body_uses_previous_response_delta_when_history_matches() {
        let previous_user = json!({
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "one"}]
        });
        let previous_assistant = json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "two"}]
        });
        let next_user = json!({
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "three"}]
        });
        let last_request_body = json!({
            "model": "gpt-5.6-codex",
            "stream": true,
            "input": [previous_user.clone()]
        });
        let current_body = json!({
            "model": "gpt-5.6-codex",
            "stream": true,
            "input": [previous_user, previous_assistant.clone(), next_user.clone()]
        });
        let mut session = CodexWebSocketConnection::default();
        session.last_request_body = Some(last_request_body);
        session.last_response = Some(
            crate::chat::openai_codex_ws::OpenAICodexWebSocketLastResponse {
                response_id: "resp_1".to_string(),
                output_items: vec![previous_assistant],
            },
        );

        let message = prepare_openai_codex_websocket_body(&current_body, &session);

        assert_eq!(message["type"], json!("response.create"));
        assert_eq!(message["previous_response_id"], json!("resp_1"));
        assert_eq!(message["input"], json!([next_user]));
    }

    #[test]
    fn explicit_in_stream_status_is_classified_as_rate_limit() {
        let mut collector = ReplayCollector::default();
        let mut accumulators = [ChoiceAccumulator::default()];
        let error = process_stream_event_data(
            get_adapter(WireFormat::AnthropicMessages),
            "",
            r#"{"type":"error","error":{"status":429,"message":"request rejected"}}"#,
            &mut accumulators,
            &mut collector,
            true,
        )
        .unwrap_err();
        assert_eq!(
            refact_core::retry_policy::classify_user_error(&error),
            refact_core::retry_policy::UserErrorCategory::ProviderRateLimit
        );
    }

    #[test]
    fn websocket_missing_response_requires_a_structured_rejection_code() {
        assert!(codex_websocket_missing_response(
            &json!({"error":{"code":"previous_response_not_found"}})
        ));
        assert!(!codex_websocket_missing_response(
            &json!({"status":429,"error":{"code":"previous_response_not_found"}})
        ));
        assert!(!codex_websocket_missing_response(
            &json!({"error":{"message":"previous_response_id missing status=401"}})
        ));
    }

    #[test]
    fn cache_guard_is_not_committed_for_retryable_http_errors() {
        assert!(!should_commit_cache_guard_after_http_success(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            r#"{"error":{"message":"rate limit"}}"#,
        ));
        assert!(!should_commit_cache_guard_after_http_success(
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
            r#"{"error":{"message":"overloaded"}}"#,
        ));
    }

    #[test]
    fn cache_guard_is_not_committed_for_context_limit_errors() {
        assert!(!should_commit_cache_guard_after_http_success(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"context length exceeded"}}"#,
        ));
        assert!(!should_commit_cache_guard_after_http_success(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            r#"{"error":{"message":"This model's maximum context length is 128000 tokens"}}"#,
        ));
    }

    #[test]
    fn cache_guard_is_committed_for_non_retryable_http_errors() {
        assert!(should_commit_cache_guard_after_http_success(
            reqwest::StatusCode::UNAUTHORIZED,
            r#"{"error":{"message":"invalid api key"}}"#,
        ));
    }

    #[test]
    fn stream_error_with_partial_output_does_not_retry_transient_error() {
        let abort = AtomicBool::new(false);
        let error = LlmStreamError::new("LLM error (503 Service Unavailable): overloaded", true);

        assert!(matches!(
            error.retry_decision(),
            RetryDecision::Retry { .. }
        ));
        assert!(!error.should_retry(0, &abort));
    }

    #[test]
    fn stream_error_without_partial_output_retries_transient_error() {
        let abort = AtomicBool::new(false);
        let error = LlmStreamError::new("LLM error (503 Service Unavailable): overloaded", false);

        assert!(matches!(
            error.retry_decision(),
            RetryDecision::Retry { .. }
        ));
        assert!(error.should_retry(0, &abort));
    }

    #[test]
    fn user_cancelled_with_partial_output_does_not_retry() {
        let abort = AtomicBool::new(false);
        let error = LlmStreamError::new(ABORT_ERROR_MESSAGE, true);

        assert!(error.retry_decision().is_user_cancelled());
        assert!(!error.should_retry(0, &abort));
    }

    #[test]
    fn mid_stream_disconnect_with_partial_output_does_not_retry() {
        let abort = AtomicBool::new(false);
        let error = LlmStreamError::new(
            "LLM stream ended unexpectedly without completion signal",
            true,
        );

        assert!(matches!(
            error.retry_decision(),
            RetryDecision::Retry { .. }
        ));
        assert!(!error.should_retry(0, &abort));
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_before_subscribe_is_sticky() {
        let token = tokio_util::sync::CancellationToken::new();
        let start = tokio::time::Instant::now();
        token.cancel();
        wait_for_abort_signal(Some(token)).await;
        assert_eq!(tokio::time::Instant::now(), start);
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_waiter_has_no_timer_wakes() {
        use std::sync::atomic::AtomicUsize;
        use std::task::{Wake, Waker};

        #[derive(Default)]
        struct WakeCount(AtomicUsize);
        impl Wake for WakeCount {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let count = Arc::new(WakeCount::default());
        let waker = Waker::from(count.clone());
        let token = tokio_util::sync::CancellationToken::new();
        let mut future = Box::pin(wait_for_abort_signal(Some(token.clone())));
        assert!(std::future::Future::poll(
            future.as_mut(),
            &mut std::task::Context::from_waker(&waker)
        )
        .is_pending());
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(count.0.load(Ordering::SeqCst), 0);
        token.cancel();
        assert_eq!(count.0.load(Ordering::SeqCst), 1);
        future.await;
    }

    #[test]
    fn anthropic_eof_after_stop_reason_can_finish_stream() {
        let mut acc = ChoiceAccumulator::default();
        acc.finish_reason = Some("end_turn".to_string());

        assert!(should_finish_on_anthropic_stop_reason_eof(
            WireFormat::AnthropicMessages,
            &[acc],
        ));
    }

    #[test]
    fn anthropic_eof_without_stop_reason_stays_unexpected() {
        let acc = ChoiceAccumulator::default();

        assert!(!should_finish_on_anthropic_stop_reason_eof(
            WireFormat::AnthropicMessages,
            &[acc],
        ));
    }

    #[test]
    fn non_anthropic_eof_after_stop_reason_stays_unexpected() {
        let mut acc = ChoiceAccumulator::default();
        acc.finish_reason = Some("end_turn".to_string());

        assert!(!should_finish_on_anthropic_stop_reason_eof(
            WireFormat::OpenaiChatCompletions,
            &[acc],
        ));
    }

    #[test]
    fn function_calls_xml_is_not_emitted_as_content() {
        let mut acc = ChoiceAccumulator::default();
        let mut ops = Vec::new();

        route_append_content_without_function_calls(
            &mut acc,
            &mut ops,
            "Before <function_calls><invoke name=\"mcp_tool_search\"><parameter name=\"query\">x"
                .to_string(),
            None,
        );
        route_append_content_without_function_calls(
            &mut acc,
            &mut ops,
            "</parameter></invoke></function_calls> after".to_string(),
            None,
        );
        flush_pending_function_calls_parse(&mut acc, &mut ops);

        assert_eq!(acc.content, "Before  after");
        assert!(ops.iter().all(|op| match op {
            DeltaOp::AppendContent {
                text,
            } =>
                !text.contains("<function_calls>")
                    && !text.contains("<invoke")
                    && !text.contains("<parameter"),
            _ => true,
        }));
    }

    #[test]
    fn partial_function_calls_open_tag_is_buffered() {
        let mut acc = ChoiceAccumulator::default();
        let mut ops = Vec::new();

        route_append_content_without_function_calls(
            &mut acc,
            &mut ops,
            "Before <function".to_string(),
            None,
        );
        assert_eq!(acc.content, "Before ");
        assert_eq!(acc.pending_function_calls_parse, "<function");

        route_append_content_without_function_calls(
            &mut acc,
            &mut ops,
            "_calls>hidden</function_calls> after".to_string(),
            None,
        );
        flush_pending_function_calls_parse(&mut acc, &mut ops);

        assert_eq!(acc.content, "Before  after");
    }

    #[test]
    fn split_with_partial_literal_suffix_handles_multibyte_boundaries() {
        let text = "aaaaaaaaaaaaa🙂<";

        let (emit, keep) = split_with_partial_literal_suffix(text, FUNCTION_CALLS_OPEN_TAG);

        assert_eq!(emit, "aaaaaaaaaaaaa🙂");
        assert_eq!(keep, "<");
    }

    #[test]
    fn function_calls_parser_handles_multibyte_before_partial_open_tag() {
        let mut acc = ChoiceAccumulator::default();
        let mut ops = Vec::new();

        route_append_content_without_function_calls(
            &mut acc,
            &mut ops,
            "aaaaaaaaaaaaa🙂<".to_string(),
            None,
        );

        assert_eq!(acc.content, "aaaaaaaaaaaaa🙂");
        assert_eq!(acc.pending_function_calls_parse, "<");
        assert!(matches!(
            ops.last(),
            Some(DeltaOp::AppendContent { text }) if text == "aaaaaaaaaaaaa🙂"
        ));
    }

    #[test]
    fn function_calls_parser_handles_multibyte_before_partial_close_tag() {
        let mut acc = ChoiceAccumulator {
            inside_function_calls_tag: true,
            pending_function_calls_parse: "aaaaaaaaaaaaa🙂</".to_string(),
            ..Default::default()
        };
        let mut ops = Vec::new();

        route_append_content_without_function_calls(&mut acc, &mut ops, "".to_string(), None);

        assert_eq!(acc.function_calls_xml_raw, "aaaaaaaaaaaaa🙂");
        assert_eq!(acc.pending_function_calls_parse, "</");
        assert!(ops.is_empty());
    }

    #[test]
    fn websocket_headers_override_beta_and_omit_http_only_metadata() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::AUTHORIZATION,
            reqwest::header::HeaderValue::from_static("Bearer tok"),
        );
        headers.insert(
            reqwest::header::ACCEPT,
            reqwest::header::HeaderValue::from_static("text/event-stream"),
        );
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        );
        headers.insert(
            "OpenAI-Beta",
            reqwest::header::HeaderValue::from_static("responses=experimental"),
        );
        headers.insert(
            crate::providers::openai_codex::CODEX_WEBSOCKET_ENDPOINT_HEADER,
            reqwest::header::HeaderValue::from_static(
                "wss://chatgpt.com/backend-api/codex/responses",
            ),
        );

        let entries = websocket_header_entries(&headers, Some("turn-state-1")).unwrap();
        let map: HashMap<_, _> = entries.into_iter().collect();

        assert_eq!(
            map.get("authorization").map(String::as_str),
            Some("Bearer tok")
        );
        assert_eq!(
            map.get("openai-beta").map(String::as_str),
            Some("responses_websockets=2026-02-06")
        );
        assert_eq!(
            map.get("x-codex-turn-state").map(String::as_str),
            Some("turn-state-1")
        );
        assert!(!map.contains_key("accept"));
        assert!(!map.contains_key("content-type"));
        assert!(!map.contains_key(crate::providers::openai_codex::CODEX_WEBSOCKET_ENDPOINT_HEADER));
    }

    #[test]
    fn websocket_parse_errors_are_fatal_before_replay() {
        let adapter = get_adapter(crate::llm::WireFormat::OpenaiResponses);
        let mut accumulators = vec![ChoiceAccumulator::default()];
        let mut collector = ReplayCollector::default();

        let err = process_stream_event_data(
            adapter,
            "",
            "not json",
            &mut accumulators,
            &mut collector,
            true,
        )
        .unwrap_err();

        assert!(err.contains("Malformed stream chunk"));
        assert!(collector.events.is_empty());
    }

    const CODEX_WS_TEST_TIMEOUT: Duration = Duration::from_secs(5);
    type CodexTestSocket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

    #[derive(Default)]
    struct CodexObservedCollector {
        replay: ReplayCollector,
        first_content: Option<tokio::sync::oneshot::Sender<String>>,
        activity: Arc<tokio::sync::Notify>,
    }

    impl StreamCollector for CodexObservedCollector {
        fn on_activity(&mut self) {
            self.activity.notify_one();
        }

        fn on_delta_ops(&mut self, choice_idx: usize, ops: Vec<DeltaOp>) {
            let first = self.first_content.as_ref().and_then(|_| {
                ops.iter().find_map(|op| match op {
                    DeltaOp::AppendContent {
                        text,
                    } => Some(text.clone()),
                    _ => None,
                })
            });
            self.replay.on_delta_ops(choice_idx, ops);
            if let Some(text) = first {
                if let Some(first_content) = self.first_content.take() {
                    let _ = first_content.send(text);
                }
            }
        }

        fn on_usage(&mut self, usage: &ChatUsage) {
            self.replay.on_usage(usage);
        }

        fn on_finish(&mut self, choice_idx: usize, finish_reason: Option<String>) {
            self.replay.on_finish(choice_idx, finish_reason);
        }
    }

    impl CodexObservedCollector {
        fn content_deltas(&self) -> Vec<&str> {
            self.replay
                .events
                .iter()
                .filter_map(|event| match event {
                    CollectorReplayEvent::DeltaOps(_, ops) => Some(ops),
                    _ => None,
                })
                .flatten()
                .filter_map(|op| match op {
                    DeltaOp::AppendContent {
                        text,
                    } => Some(text.as_str()),
                    _ => None,
                })
                .collect()
        }
    }

    async fn codex_ws_test_request(
        listener: &tokio::net::TcpListener,
        http: &CountingServer,
        abort: Option<(Arc<AtomicBool>, tokio_util::sync::CancellationToken)>,
        progress: Option<StreamProgress>,
    ) -> (
        tokio::task::JoinHandle<(
            Result<LlmStreamOutcome, LlmStreamError>,
            CodexObservedCollector,
        )>,
        tokio::sync::oneshot::Receiver<String>,
        Arc<tokio::sync::Notify>,
    ) {
        let app = app_with_privacy_policy(privacy_policy("openai_codex")).await;
        codex_ws_test_spawn(app, listener, http, None, abort, progress)
    }

    fn codex_ws_test_spawn(
        app: AppState,
        listener: &tokio::net::TcpListener,
        http: &CountingServer,
        chat_id: Option<String>,
        abort: Option<(Arc<AtomicBool>, tokio_util::sync::CancellationToken)>,
        progress: Option<StreamProgress>,
    ) -> (
        tokio::task::JoinHandle<(
            Result<LlmStreamOutcome, LlmStreamError>,
            CodexObservedCollector,
        )>,
        tokio::sync::oneshot::Receiver<String>,
        Arc<tokio::sync::Notify>,
    ) {
        // Match the Codex backend selector without leaving the loopback interface.
        let mut model = header_retry_model(
            "openai_codex",
            format!("{}/chatgpt.com/backend-api/codex/responses", http.endpoint),
            2,
        );
        model.wire_format = WireFormat::OpenaiResponses;
        model.extra_headers.insert(
            crate::providers::openai_codex::CODEX_WEBSOCKET_ENDPOINT_HEADER.to_string(),
            format!("ws://{}/codex/responses", listener.local_addr().unwrap()),
        );
        let mut params = controlled_params(&model, None, abort);
        params.allow_websocket = true;
        params.chat_id = chat_id;
        let (first_content, received) = tokio::sync::oneshot::channel();
        let mut collector = CodexObservedCollector {
            first_content: Some(first_content),
            ..Default::default()
        };
        let activity = collector.activity.clone();
        #[cfg(test)]
        let idle = CODEX_WS_IDLE_OVERRIDE
            .try_with(|value| *value)
            .unwrap_or(CODEX_WS_IDLE_TIMEOUT);
        let barrier = CODEX_WS_CLOSE_BARRIER.try_with(Clone::clone).ok();
        let max_age = CODEX_WS_MAX_AGE_OVERRIDE
            .try_with(|value| *value)
            .unwrap_or(CODEX_WS_MAX_AGE);
        let task = tokio::spawn(CODEX_WS_IDLE_OVERRIDE.scope(
            idle,
            CODEX_WS_MAX_AGE_OVERRIDE.scope(max_age, async move {
                let run = async {
                    let result = tokio::time::timeout(
                        CODEX_WS_TEST_TIMEOUT,
                        run_llm_stream_with_prepare_started(
                            app,
                            params,
                            &mut collector,
                            None,
                            progress,
                            None,
                        ),
                    )
                    .await
                    .expect("Codex WebSocket request must finish");
                    (result, collector)
                };
                if let Some(barrier) = barrier {
                    CODEX_WS_CLOSE_BARRIER.scope(barrier, run).await
                } else {
                    run.await
                }
            }),
        ));
        (task, received, activity)
    }

    async fn codex_ws_test_accept(listener: &tokio::net::TcpListener) -> CodexTestSocket {
        tokio::time::timeout(CODEX_WS_TEST_TIMEOUT, async {
            let (socket, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(socket).await.unwrap()
        })
        .await
        .expect("Codex WebSocket handshake must arrive")
    }

    async fn codex_ws_test_recv(websocket: &mut CodexTestSocket) -> Value {
        let message = tokio::time::timeout(CODEX_WS_TEST_TIMEOUT, websocket.next())
            .await
            .expect("response.create must arrive")
            .unwrap()
            .unwrap();
        let value: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
        assert_eq!(value["type"], "response.create");
        value
    }

    async fn codex_ws_test_send(websocket: &mut CodexTestSocket, event: Value) {
        websocket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                event.to_string().into(),
            ))
            .await
            .unwrap();
    }

    async fn codex_ws_test_delta(websocket: &mut CodexTestSocket, text: &str) {
        codex_ws_test_send(
            websocket,
            json!({"type": "response.output_text.delta", "delta": text}),
        )
        .await;
    }

    async fn codex_ws_test_created(websocket: &mut CodexTestSocket) {
        codex_ws_test_send(
            websocket,
            json!({"type": "response.created", "response": {"id": "main"}}),
        )
        .await;
    }

    async fn codex_ws_test_complete(websocket: &mut CodexTestSocket, id: &str, tokens: u32) {
        codex_ws_test_send(
            websocket,
            json!({
                "type": "response.completed",
                "response": {"id": id, "status": "completed", "output": [],
                             "usage": {"input_tokens": tokens, "output_tokens": 1}},
            }),
        )
        .await;
    }

    async fn codex_ws_test_begin(websocket: &mut CodexTestSocket) {
        let main = codex_ws_test_recv(websocket).await;
        assert!(main.get("generate").is_none());
        assert!(main.get("previous_response_id").is_none());
        codex_ws_test_created(websocket).await;
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn codex_websocket_delivers_live_ordered_deltas_without_prewarm_output() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = counting_server(Some("500 Internal Server Error")).await;
        let mut session = ChatSession::new("codex-progress-test".into());
        let draft = ChatMessage::new("assistant".to_string(), String::new());
        let message_id = draft.message_id.clone();
        session.draft_message = Some(draft);
        let mut progress_receiver = session.subscribe();
        let turn_id = session.begin_turn_progress().unwrap();
        let baseline_seq = session.event_seq;
        let session = Arc::new(tokio::sync::Mutex::new(session));
        let progress = StreamProgress::new(&session, turn_id, message_id);
        let (task, first_content, _) =
            codex_ws_test_request(&listener, &http, None, Some(progress)).await;

        let mut websocket = codex_ws_test_accept(&listener).await;
        codex_ws_test_begin(&mut websocket).await;
        assert_eq!(
            session.lock().await.turn_progress().unwrap().stage,
            TurnProgressStage::Provider
        );
        assert!(session.lock().await.event_seq > baseline_seq);
        for stage in [
            TurnProgressStage::Queued,
            TurnProgressStage::Privacy,
            TurnProgressStage::Provider,
        ] {
            let raw = progress_receiver.try_recv().unwrap();
            let event: refact_chat_api::EventEnvelope = serde_json::from_str(raw.as_str()).unwrap();
            assert!(matches!(event.event,
                refact_chat_api::ChatEvent::TurnProgressUpdated { turn_progress }
                    if turn_progress.turn_id.get() == turn_id && turn_progress.stage == stage));
        }

        codex_ws_test_delta(&mut websocket, "first|").await;
        // The server cannot send the remaining deltas or completion until the caller saw this one.
        assert_eq!(
            tokio::time::timeout(CODEX_WS_TEST_TIMEOUT, first_content)
                .await
                .unwrap()
                .unwrap(),
            "first|"
        );
        assert!(!task.is_finished());
        let tail: Vec<_> = (0..256).map(|i| format!("{i}|")).collect();
        for text in &tail {
            codex_ws_test_delta(&mut websocket, text).await;
        }
        codex_ws_test_complete(&mut websocket, "main", 7).await;

        let (outcome, collector) = task.await.unwrap();
        let LlmStreamOutcome::Choices(choices) = outcome.unwrap() else {
            panic!("unexpected cache guard pause");
        };
        assert_eq!(choices[0].content, format!("first|{}", tail.concat()));
        assert_eq!(
            collector.content_deltas(),
            std::iter::once("first|")
                .chain(tail.iter().map(String::as_str))
                .collect::<Vec<_>>()
        );
        let usage: Vec<_> = collector
            .replay
            .events
            .iter()
            .filter_map(|event| match event {
                CollectorReplayEvent::Usage(usage) => Some(usage.prompt_tokens),
                _ => None,
            })
            .collect();
        assert_eq!(usage, vec![7]);
        assert_eq!(
            collector
                .replay
                .events
                .iter()
                .filter(|event| matches!(event, CollectorReplayEvent::Finish(..)))
                .count(),
            1
        );
        assert!(
            matches!(collector.replay.events.last(), Some(CollectorReplayEvent::Finish(0, Some(reason))) if reason == "stop")
        );
        assert_eq!(http.hits.load(Ordering::SeqCst), 0);
    }

    pub(super) async fn assert_codex_websocket_partial_failure(
        provider_error: Option<Value>,
        send_content: bool,
    ) -> LlmStreamError {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = counting_server(Some("500 Internal Server Error")).await;
        let (task, first_content, _) = codex_ws_test_request(&listener, &http, None, None).await;
        let mut websocket = codex_ws_test_accept(&listener).await;
        codex_ws_test_begin(&mut websocket).await;
        if send_content {
            codex_ws_test_delta(&mut websocket, "partial").await;
            assert_eq!(
                tokio::time::timeout(CODEX_WS_TEST_TIMEOUT, first_content)
                    .await
                    .unwrap()
                    .unwrap(),
                "partial"
            );
        }
        if let Some(error) = provider_error {
            codex_ws_test_send(&mut websocket, error).await;
        }
        drop(websocket);
        let (result, collector) = tokio::select! {
            biased;
            _ = listener.accept() => panic!("must not open another WebSocket after partial output"),
            result = task => result.unwrap(),
        };
        let error = result.err().expect("the interrupted WebSocket must fail");
        assert!(error.partial_output_emitted);
        assert_eq!(
            collector.content_deltas(),
            send_content
                .then_some("partial")
                .into_iter()
                .collect::<Vec<_>>()
        );
        assert_eq!(http.hits.load(Ordering::SeqCst), 0);
        error
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn codex_websocket_disconnect_after_output_does_not_retry_or_fallback() {
        let error = assert_codex_websocket_partial_failure(None, true).await;
        assert_eq!(error.message, DELIVERY_UNKNOWN);
        assert!(!error.permits_automatic_retry());
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn codex_websocket_missing_response_before_any_response_event_retries_without_state() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = counting_server(Some("500 Internal Server Error")).await;
        let app = app_with_privacy_policy(privacy_policy("openai_codex")).await;
        let id = "codex-incremental-output".to_owned();
        let session = Arc::new(tokio::sync::Mutex::new(ChatSession::new(id.clone())));
        app.chat.sessions.write().await.insert(id.clone(), session);
        let (first, _, _) =
            codex_ws_test_spawn(app.clone(), &listener, &http, Some(id.clone()), None, None);
        let mut socket = codex_ws_test_accept(&listener).await;
        codex_ws_test_begin(&mut socket).await;
        codex_ws_test_complete(&mut socket, "first", 1).await;
        assert!(first.await.unwrap().0.is_ok());
        let (second, _, _) =
            codex_ws_test_spawn(app.clone(), &listener, &http, Some(id), None, None);
        assert_eq!(
            codex_ws_test_recv(&mut socket).await["previous_response_id"],
            "first"
        );
        // A rejection before any response event is definitive and permits replay, but the
        // replay still has to re-admit against live authority without waiting for this writer.
        let _writer = app.model.providers.write().await;
        codex_ws_test_send(&mut socket, json!({"type":"error", "error":{"code":"previous_response_not_found", "message":"missing state"}})).await;
        assert!(codex_ws_test_recv(&mut socket)
            .await
            .get("previous_response_id")
            .is_none());
        codex_ws_test_complete(&mut socket, "second", 2).await;
        assert!(second.await.unwrap().0.is_ok());
        assert_eq!(http.hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn codex_websocket_missing_response_after_response_created_is_never_replayed() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = counting_server(Some("500 Internal Server Error")).await;
        let app = app_with_privacy_policy(privacy_policy("openai_codex")).await;
        let id = "codex-incremental-accepted".to_owned();
        let session = Arc::new(tokio::sync::Mutex::new(ChatSession::new(id.clone())));
        app.chat.sessions.write().await.insert(id.clone(), session);
        let (first, _, _) =
            codex_ws_test_spawn(app.clone(), &listener, &http, Some(id.clone()), None, None);
        let mut socket = codex_ws_test_accept(&listener).await;
        codex_ws_test_begin(&mut socket).await;
        codex_ws_test_complete(&mut socket, "first", 1).await;
        assert!(first.await.unwrap().0.is_ok());
        let (second, _, _) =
            codex_ws_test_spawn(app.clone(), &listener, &http, Some(id), None, None);
        assert_eq!(
            codex_ws_test_recv(&mut socket).await["previous_response_id"],
            "first"
        );
        // The provider took the frame before it reported the missing state.
        codex_ws_test_created(&mut socket).await;
        codex_ws_test_send(&mut socket, json!({"type":"error", "error":{"code":"previous_response_not_found", "message":"missing state"}})).await;
        let replay = async {
            loop {
                match socket.next().await {
                    Some(Ok(frame)) if frame.is_text() => return frame,
                    Some(Ok(_)) => continue,
                    _ => std::future::pending::<()>().await,
                }
            }
        };
        let outcome = tokio::select! {
            biased;
            outcome = second => outcome.unwrap().0,
            frame = replay => panic!("the accepted request was replayed: {frame}"),
            _ = listener.accept() => panic!("the accepted request was replayed on a new socket"),
        };
        let error = outcome.err().expect("the request must fail");
        assert_eq!(error.message, DELIVERY_UNKNOWN);
        assert!(!error.permits_automatic_retry());
        assert!(
            codex_ws_test_closed(&mut socket).await,
            "the accepted request was replayed"
        );
        assert_eq!(http.hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn codex_websocket_eof_after_response_created_without_output_is_unknown_delivery() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = counting_server(Some("500 Internal Server Error")).await;
        let (task, _, _) = codex_ws_test_request(&listener, &http, None, None).await;
        let mut websocket = codex_ws_test_accept(&listener).await;
        codex_ws_test_begin(&mut websocket).await;
        drop(websocket);
        let (result, collector) = tokio::select! {
            biased;
            _ = listener.accept() => panic!("the accepted request was replayed on a new socket"),
            result = task => result.unwrap(),
        };
        let error = result.err().expect("the interrupted request must fail");
        assert!(!error.partial_output_emitted);
        assert!(collector.content_deltas().is_empty());
        assert_eq!(error.message, DELIVERY_UNKNOWN);
        assert!(!error.permits_automatic_retry());
        assert!(futures::poll!(Box::pin(listener.accept())).is_pending());
        assert_eq!(http.hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn codex_websocket_auth_rejection_after_output_does_not_refresh_or_resend() {
        let _refresh_guard =
            crate::providers::openai_codex::OpenAICodexProvider::lock_refresh_guard()
                .await
                .unwrap();
        for status in [401, 403] {
            let error = assert_codex_websocket_partial_failure(
                Some(json!({"type": "error", "status": status, "message": "fixture rejection"})),
                true,
            )
            .await;
            assert_eq!(error.message, DELIVERY_UNKNOWN, "{status}");
        }
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn codex_websocket_sends_prepared_frame_after_privacy_policy_rotation() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = counting_server(Some("500 Internal Server Error")).await;
        let app = app_with_privacy_policy(privacy_policy("openai_codex")).await;
        let (task, _, _) = codex_ws_test_spawn(app.clone(), &listener, &http, None, None, None);
        let (tcp, _) = tokio::time::timeout(CODEX_WS_TEST_TIMEOUT, listener.accept())
            .await
            .unwrap()
            .unwrap();
        app.gcx.privacy_policy_load.write().unwrap().policy =
            Arc::new(privacy_policy("different-provider"));
        crate::privacy::publish_test_filename_inputs(&app.gcx);
        let mut websocket = tokio_tungstenite::accept_async(tcp).await.unwrap();
        codex_ws_test_begin(&mut websocket).await;
        codex_ws_test_complete(&mut websocket, "main", 1).await;
        assert!(task.await.unwrap().0.is_ok());
        assert_eq!(http.hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn codex_websocket_registers_result_before_close() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = counting_server(Some("500 Internal Server Error")).await;
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let (task, _, _) = CODEX_WS_CLOSE_BARRIER
            .scope(
                (entered.clone(), release.clone()),
                codex_ws_test_request(&listener, &http, None, None),
            )
            .await;
        let mut websocket = codex_ws_test_accept(&listener).await;
        // The provider refuses the frame before any response event.
        codex_ws_test_recv(&mut websocket).await;
        codex_ws_test_send(
            &mut websocket,
            json!({"type":"error", "status":429, "message":"bounded"}),
        )
        .await;
        tokio::time::timeout(CODEX_WS_TEST_TIMEOUT, entered.notified())
            .await
            .unwrap();
        let received = tokio::time::timeout(CODEX_WS_TEST_TIMEOUT, task).await;
        release.notify_one();
        let (result, _) = received.expect("result was blocked by close").unwrap();
        assert_eq!(
            refact_core::retry_policy::classify_user_error(&result.err().unwrap().message),
            refact_core::retry_policy::UserErrorCategory::ProviderRateLimit
        );
        let frame = tokio::time::timeout(CODEX_WS_TEST_TIMEOUT, websocket.next())
            .await
            .unwrap();
        assert!(frame.is_some_and(|msg| msg.is_ok_and(|msg| msg.is_close())));
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn codex_websocket_delivers_success_with_unresponsive_peer_within_300ms() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = counting_server(Some("500 Internal Server Error")).await;
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let (task, _, _) = CODEX_WS_CLOSE_BARRIER
            .scope(
                (entered.clone(), release.clone()),
                codex_ws_test_request(&listener, &http, None, None),
            )
            .await;
        let mut websocket = codex_ws_test_accept(&listener).await;
        codex_ws_test_begin(&mut websocket).await;
        codex_ws_test_send(&mut websocket, json!({"type":"response.completed", "response":{"id":"success", "status":"completed", "output":[]}})).await;
        tokio::time::timeout(CODEX_WS_TEST_TIMEOUT, entered.notified())
            .await
            .unwrap();
        let received = tokio::time::timeout(Duration::from_millis(300), task).await;
        release.notify_one();
        let (result, _) = received.expect("result was blocked by close").unwrap();
        assert!(result.is_ok(), "{:?}", result.err());
        let frame = tokio::time::timeout(CODEX_WS_TEST_TIMEOUT, websocket.next())
            .await
            .unwrap();
        assert!(frame.is_some_and(|msg| msg.is_ok_and(|msg| msg.is_close())));
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn codex_websocket_closes_idle_socket_when_oauth_epoch_changes() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let app = app_with_privacy_policy(privacy_policy("openai_codex")).await;
        let epoch = {
            let mut registry = app.model.providers.write().await;
            registry.add(Box::new(
                crate::providers::openai_codex::OpenAICodexProvider::default(),
            ));
            registry.auth_epoch("openai_codex").unwrap()
        };
        let id = "codex-revoked".to_owned();
        let chat = Arc::new(tokio::sync::Mutex::new(ChatSession::new(id.clone())));
        app.chat
            .sessions
            .write()
            .await
            .insert(id.clone(), chat.clone());
        let mut model = model_record("openai_codex");
        model.endpoint = "https://chatgpt.com/backend-api/codex/responses".into();
        model.wire_format = WireFormat::OpenaiResponses;
        model.extra_headers.insert(
            crate::providers::oauth_refresh::OAUTH_AUTH_EPOCH_HEADER.to_owned(),
            epoch.to_string(),
        );
        let mut params = controlled_params(&model, None, None);
        params.chat_id = Some(id);
        let endpoint = format!("ws://{}/", listener.local_addr().unwrap());
        let mut collector = ReplayCollector::default();
        let mut partial = false;
        let job = run_codex_websocket_job(
            &app,
            &params,
            &endpoint,
            HttpParts {
                url: endpoint.clone(),
                headers: Default::default(),
                body: json!({"input": "fixture"}),
            },
            Duration::from_secs(5),
            None,
            &mut collector,
            &mut partial,
        );
        let peer = async {
            let mut socket = codex_ws_test_accept(&listener).await;
            codex_ws_test_begin(&mut socket).await;
            {
                let mut registry = app.model.providers.write().await;
                let same_provider = registry.get("openai_codex").unwrap().clone_box();
                registry.add(same_provider);
                assert_eq!(registry.auth_epoch("openai_codex"), Some(epoch));
            }
            codex_ws_test_complete(&mut socket, "main", 1).await;
            socket
        };
        let (outcome, mut socket) = tokio::join!(job, peer);
        assert!(outcome.is_ok());
        let jobs = chat
            .lock()
            .await
            .openai_codex_websocket
            .worker
            .as_ref()
            .unwrap()
            .jobs
            .clone();
        let mut writer = app.model.providers.write().await;
        writer.remove("openai_codex").unwrap();
        tokio::time::timeout(CODEX_WS_TEST_TIMEOUT, jobs.closed())
            .await
            .unwrap();
        assert!(tokio::time::timeout(CODEX_WS_TEST_TIMEOUT, socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .is_close());
        drop(writer);
    }

    /// Whether a superseded socket ended without carrying another frame.
    async fn codex_ws_test_closed(websocket: &mut CodexTestSocket) -> bool {
        match tokio::time::timeout(CODEX_WS_TEST_TIMEOUT, websocket.next()).await {
            Ok(None | Some(Err(_))) => true,
            Ok(Some(Ok(message))) => message.is_close(),
            Err(_) => false,
        }
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn codex_opens_a_new_socket_before_a_request_would_outlive_the_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = counting_server(Some("500 Internal Server Error")).await;
        let app = app_with_privacy_policy(privacy_policy("openai_codex")).await;
        let id = "codex-aged".to_owned();
        let session = Arc::new(tokio::sync::Mutex::new(ChatSession::new(id.clone())));
        app.chat
            .sessions
            .write()
            .await
            .insert(id.clone(), session.clone());
        let (first, _, _) =
            codex_ws_test_spawn(app.clone(), &listener, &http, Some(id.clone()), None, None);
        let mut aged = codex_ws_test_accept(&listener).await;
        codex_ws_test_begin(&mut aged).await;
        codex_ws_test_complete(&mut aged, "first", 1).await;
        assert!(first.await.unwrap().0.is_ok());

        // The open socket is now past the age at which a request may start on it.
        let (second, _, _) = CODEX_WS_MAX_AGE_OVERRIDE.sync_scope(Duration::ZERO, || {
            codex_ws_test_spawn(app.clone(), &listener, &http, Some(id.clone()), None, None)
        });
        let mut fresh = codex_ws_test_accept(&listener).await;
        let request = codex_ws_test_recv(&mut fresh).await;
        assert!(
            request.get("previous_response_id").is_none(),
            "no state crosses connections"
        );
        codex_ws_test_created(&mut fresh).await;
        codex_ws_test_complete(&mut fresh, "second", 1).await;
        assert!(second.await.unwrap().0.is_ok());
        assert!(
            codex_ws_test_closed(&mut aged).await,
            "the aged socket carried another frame"
        );
        assert!(futures::poll!(Box::pin(listener.accept())).is_pending());
        assert_eq!(http.hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn codex_connection_limit_retires_the_socket_without_resending() {
        let limit = json!({
            "type": "error",
            "status": 400,
            "error": {
                "code": "websocket_connection_limit_reached",
                "message": "Responses websocket connection limit reached (60 minutes). Create a new websocket connection to continue",
            },
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = counting_server(Some("500 Internal Server Error")).await;
        let app = app_with_privacy_policy(privacy_policy("openai_codex")).await;
        let id = "codex-connection-limit".to_owned();
        let session = Arc::new(tokio::sync::Mutex::new(ChatSession::new(id.clone())));
        app.chat
            .sessions
            .write()
            .await
            .insert(id.clone(), session.clone());
        let (first, _, _) =
            codex_ws_test_spawn(app.clone(), &listener, &http, Some(id.clone()), None, None);
        let mut limited = codex_ws_test_accept(&listener).await;
        codex_ws_test_recv(&mut limited).await;
        codex_ws_test_send(&mut limited, limit).await;
        // The frame was written, so delivery is unknown: the turn fails and nothing is resent.
        let outcome = tokio::select! {
            biased;
            _ = listener.accept() => panic!("the request was resent on a new socket"),
            outcome = first => outcome.unwrap().0,
        };
        assert_eq!(outcome.err().unwrap().message, DELIVERY_UNKNOWN);
        assert!(
            codex_ws_test_closed(&mut limited).await,
            "the limited socket carried another frame"
        );
        assert!(
            futures::poll!(Box::pin(listener.accept())).is_pending(),
            "the request was resent"
        );

        // The next turn goes out once, on a new socket.
        let (second, _, _) =
            codex_ws_test_spawn(app.clone(), &listener, &http, Some(id.clone()), None, None);
        let mut fresh = codex_ws_test_accept(&listener).await;
        codex_ws_test_begin(&mut fresh).await;
        codex_ws_test_complete(&mut fresh, "second", 1).await;
        assert!(second.await.unwrap().0.is_ok());
        assert!(futures::poll!(Box::pin(listener.accept())).is_pending());
        assert_eq!(http.hits.load(Ordering::SeqCst), 0);
    }

    /// A Codex OAuth model whose WebSocket endpoint is `listener`, with "prepared-access"
    /// committed for its account.
    async fn codex_oauth_ws_app(listener: &tokio::net::TcpListener) -> (AppState, BaseModelRecord) {
        use crate::providers::openai_codex::{OpenAICodexProvider, CODEX_WEBSOCKET_ENDPOINT_HEADER};
        let app = app_with_privacy_policy(privacy_policy("openai_codex")).await;
        let mut provider = OpenAICodexProvider::default();
        provider.oauth_tokens.access_token = "prepared-access".into();
        provider.oauth_tokens.expires_at = i64::MAX;
        provider.enabled_models.push("model".into());
        let epoch = {
            let mut registry = app.gcx.providers.write().await;
            registry.add(Box::new(provider));
            registry.auth_epoch("openai_codex").unwrap()
        };
        let mut model = model_record("openai_codex");
        model.endpoint = "https://chatgpt.com/backend-api/codex/responses".into();
        model.wire_format = WireFormat::OpenaiResponses;
        model.extra_headers.insert(
            crate::providers::oauth_refresh::OAUTH_AUTH_EPOCH_HEADER.into(),
            epoch.to_string(),
        );
        model.extra_headers.insert(
            CODEX_WEBSOCKET_ENDPOINT_HEADER.into(),
            format!("ws://{}/codex/responses", listener.local_addr().unwrap()),
        );
        (app, model)
    }

    /// Accepts a Codex socket and reads the bearer it opened with and its first frame.
    async fn codex_oauth_ws_accept(
        listener: &tokio::net::TcpListener,
    ) -> (CodexTestSocket, String) {
        let authorization = Arc::new(std::sync::Mutex::new(None));
        let observed = authorization.clone();
        let (tcp, _) = tokio::time::timeout(CODEX_WS_TEST_TIMEOUT, listener.accept())
            .await
            .expect("the Codex handshake must arrive")
            .unwrap();
        let socket = tokio_tungstenite::accept_hdr_async(
            tcp,
            move |request: &tokio_tungstenite::tungstenite::handshake::server::Request,
                  response| {
                *observed.lock().unwrap() = request
                    .headers()
                    .get("authorization")
                    .map(|value| value.to_str().unwrap().to_owned());
                Ok(response)
            },
        )
        .await
        .unwrap();
        let bearer = authorization.lock().unwrap().clone().unwrap_or_default();
        (socket, bearer)
    }

    /// Sends a Codex request, lets the provider answer its first frame with `answer` after
    /// a same-account rotation committed "rotated-access", so that a refresh would succeed,
    /// and returns the outcome when no second socket was opened.
    async fn codex_oauth_refusal_is_not_replayed(answer: Vec<Value>) -> LlmStreamError {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (app, model) = codex_oauth_ws_app(&listener).await;
        let (hook, mut attempts) = tokio::sync::mpsc::unbounded_channel();
        let send = tokio::spawn({
            let app = app.clone();
            HTTP_ATTEMPT_HOOK.scope(hook, async move {
                let mut params = controlled_params(&model, None, None);
                params.allow_websocket = true;
                run_llm_stream(app, params, &mut ReplayCollector::default()).await
            })
        });
        let (mut socket, bearer) = codex_oauth_ws_accept(&listener).await;
        assert_eq!(bearer, "Bearer prepared-access");
        codex_ws_test_recv(&mut socket).await;
        rotate_codex_bearer(&app, "rotated-access").await;
        for event in answer {
            codex_ws_test_send(&mut socket, event).await;
        }
        let outcome = tokio::select! {
            biased;
            _ = listener.accept() => panic!("the refused request was replayed on a new socket"),
            outcome = send => outcome.unwrap(),
        };
        assert!(
            codex_ws_test_closed(&mut socket).await,
            "the refused socket carried another frame"
        );
        assert!(
            futures::poll!(Box::pin(listener.accept())).is_pending(),
            "the request was replayed"
        );
        assert!(attempts.recv().await.is_none(), "no HTTP fallback send");
        outcome.err().expect("the refusal must fail the request")
    }

    async fn rotate_codex_bearer(app: &AppState, token: &str) {
        use crate::providers::openai_codex::OpenAICodexProvider;
        let mut registry = app.gcx.providers.write().await;
        let mut rotation = registry
            .get_mut_for_oauth_rotation("openai_codex", true)
            .unwrap();
        rotation
            .as_any_mut()
            .downcast_mut::<OpenAICodexProvider>()
            .unwrap()
            .oauth_tokens
            .access_token = token.into();
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn codex_connection_limit_with_an_auth_status_is_never_replayed() {
        let limit = json!({
            "type": "error",
            "status": 401,
            "error": {"code": "websocket_connection_limit_reached", "message": "connection limit"},
        });
        let error = codex_oauth_refusal_is_not_replayed(vec![limit]).await;
        assert_eq!(error.message, DELIVERY_UNKNOWN);
        assert!(!error.permits_automatic_retry());
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn d10_codex_connection_limit_is_not_masked_by_nested_code() {
        for code in [
            Value::Null,
            json!("invalid_api_key"),
            json!("previous_response_not_found"),
        ] {
            let error = codex_oauth_refusal_is_not_replayed(vec![json!({
                "type": "error", "status": 401, "code": "websocket_connection_limit_reached",
                "error": {"code": code, "message": "fixture rejection"},
            })])
            .await;
            assert_eq!(error.message, DELIVERY_UNKNOWN);
            assert!(!error.permits_automatic_retry());
        }
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn codex_auth_refusal_after_response_created_is_never_replayed() {
        for status in [401, 403] {
            let created = json!({"type": "response.created", "response": {"id": "main"}});
            let refusal =
                json!({"type": "error", "status": status, "message": "fixture rejection"});
            let error = codex_oauth_refusal_is_not_replayed(vec![created, refusal]).await;
            assert_eq!(error.message, DELIVERY_UNKNOWN, "{status}");
            assert!(!error.permits_automatic_retry());
        }
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn codex_refusal_naming_another_request_is_unknown_delivery() {
        for foreign in [
            json!({"type": "error", "status": 401, "response_id": "resp_other", "message": "fixture rejection"}),
            json!({"type": "error", "status": 401, "error": {"request_id": "req_other", "message": "fixture rejection"}}),
        ] {
            let error = codex_oauth_refusal_is_not_replayed(vec![foreign.clone()]).await;
            assert_eq!(error.message, DELIVERY_UNKNOWN, "{foreign}");
            assert!(!error.permits_automatic_retry());
        }
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn d10_codex_refusal_checks_both_id_locations() {
        for event in [
            json!({"type": "error", "status": 401, "request_id": null, "error": {"request_id": "foreign", "message": "fixture rejection"}}),
            json!({"type": "error", "status": 401, "previous_response_id": null, "error": {"previous_response_id": "foreign", "message": "fixture rejection"}}),
            json!({"type": "error", "status": 401, "previous_response_id": 42, "message": "fixture rejection"}),
            json!({"type": "error", "status": 401, "error": {"response_id": true, "message": "fixture rejection"}}),
        ] {
            let error = codex_oauth_refusal_is_not_replayed(vec![event.clone()]).await;
            assert_eq!(error.message, DELIVERY_UNKNOWN, "{event}");
            assert!(!error.permits_automatic_retry());
        }
        assert!(codex_websocket_error_is_foreign(
            &json!({"previous_response_id": "expected", "error": {"previous_response_id": "foreign"}}),
            Some("expected"),
        ));
        assert!(!codex_websocket_error_is_foreign(
            &json!({"previous_response_id": null, "error": {"previous_response_id": "expected"}}),
            Some("expected"),
        ));
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn codex_auth_refusal_before_any_response_event_replays_once_with_the_new_bearer() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (app, model) = codex_oauth_ws_app(&listener).await;
        let (hook, mut attempts) = tokio::sync::mpsc::unbounded_channel();
        let send = tokio::spawn({
            let app = app.clone();
            HTTP_ATTEMPT_HOOK.scope(hook, async move {
                let mut params = controlled_params(&model, None, None);
                params.allow_websocket = true;
                run_llm_stream(app, params, &mut ReplayCollector::default()).await
            })
        });
        let (mut refused, bearer) = codex_oauth_ws_accept(&listener).await;
        assert_eq!(bearer, "Bearer prepared-access");
        codex_ws_test_recv(&mut refused).await;
        rotate_codex_bearer(&app, "rotated-access").await;
        codex_ws_test_send(
            &mut refused,
            json!({"type": "error", "status": 401, "message": "token expired"}),
        )
        .await;
        // A definitive refusal: the request goes out once more, with the refreshed bearer.
        let (mut current, bearer) = codex_oauth_ws_accept(&listener).await;
        assert_eq!(bearer, "Bearer rotated-access");
        codex_ws_test_begin(&mut current).await;
        codex_ws_test_complete(&mut current, "main", 1).await;
        assert!(send.await.unwrap().is_ok());
        assert!(
            codex_ws_test_closed(&mut refused).await,
            "the refused socket carried another frame"
        );
        assert!(
            futures::poll!(Box::pin(listener.accept())).is_pending(),
            "more than one replay"
        );
        assert!(attempts.recv().await.is_none(), "no HTTP fallback send");
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn codex_rotation_during_a_held_handshake_reopens_once_with_the_newest_bearer() {
        use crate::providers::openai_codex::{OpenAICodexProvider, CODEX_WEBSOCKET_ENDPOINT_HEADER};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let app = app_with_privacy_policy(privacy_policy("openai_codex")).await;
        let mut provider = OpenAICodexProvider::default();
        provider.oauth_tokens.access_token = "prepared-access".into();
        provider.oauth_tokens.expires_at = i64::MAX;
        provider.enabled_models.push("model".into());
        let epoch = {
            let mut registry = app.gcx.providers.write().await;
            registry.add(Box::new(provider));
            registry.auth_epoch("openai_codex").unwrap()
        };
        let mut model = model_record("openai_codex");
        model.endpoint = "https://chatgpt.com/backend-api/codex/responses".into();
        model.wire_format = WireFormat::OpenaiResponses;
        model.extra_headers.insert(
            crate::providers::oauth_refresh::OAUTH_AUTH_EPOCH_HEADER.into(),
            epoch.to_string(),
        );
        model.extra_headers.insert(
            CODEX_WEBSOCKET_ENDPOINT_HEADER.into(),
            format!("ws://{}/codex/responses", listener.local_addr().unwrap()),
        );
        let (hook, mut attempts) = tokio::sync::mpsc::unbounded_channel();
        let send = tokio::spawn({
            let app = app.clone();
            HTTP_ATTEMPT_HOOK.scope(hook, async move {
                let mut params = controlled_params(&model, None, None);
                params.allow_websocket = true;
                let mut collector = ReplayCollector::default();
                run_llm_stream_with_prepare_started(app, params, &mut collector, None, None, None)
                    .await
            })
        });
        let accept = |authorization: Arc<std::sync::Mutex<Option<String>>>| {
            move |request: &tokio_tungstenite::tungstenite::handshake::server::Request, response| {
                *authorization.lock().unwrap() = request
                    .headers()
                    .get("authorization")
                    .map(|value| value.to_str().unwrap().to_owned());
                Ok(response)
            }
        };
        // The handshake is held, its request already sent, while a rotation lands.
        let (held, _) = tokio::time::timeout(CODEX_WS_TEST_TIMEOUT, listener.accept())
            .await
            .expect("the first handshake must arrive")
            .unwrap();
        {
            let mut registry = app.gcx.providers.write().await;
            let mut rotation = registry
                .get_mut_for_oauth_rotation("openai_codex", true)
                .unwrap();
            rotation
                .as_any_mut()
                .downcast_mut::<OpenAICodexProvider>()
                .unwrap()
                .oauth_tokens
                .access_token = "rotated-access".into();
        }
        let first_authorization = Arc::new(std::sync::Mutex::new(None));
        let mut superseded =
            tokio_tungstenite::accept_hdr_async(held, accept(first_authorization.clone()))
                .await
                .unwrap();
        assert_eq!(
            first_authorization.lock().unwrap().as_deref(),
            Some("Bearer prepared-access")
        );

        // Nothing goes out on the superseded socket; one new socket carries the request.
        let (socket, _) = tokio::time::timeout(CODEX_WS_TEST_TIMEOUT, listener.accept())
            .await
            .expect("a superseded socket must reopen with the newest bearer")
            .unwrap();
        let second_authorization = Arc::new(std::sync::Mutex::new(None));
        let mut current =
            tokio_tungstenite::accept_hdr_async(socket, accept(second_authorization.clone()))
                .await
                .unwrap();
        assert_eq!(
            second_authorization.lock().unwrap().as_deref(),
            Some("Bearer rotated-access")
        );
        codex_ws_test_begin(&mut current).await;
        codex_ws_test_complete(&mut current, "main", 1).await;
        assert!(send.await.unwrap().is_ok());
        assert!(
            codex_ws_test_closed(&mut superseded).await,
            "the superseded socket carried a frame"
        );
        assert!(
            futures::poll!(Box::pin(listener.accept())).is_pending(),
            "more than one reopen"
        );
        assert!(attempts.recv().await.is_none(), "no HTTP fallback send");
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn codex_websocket_reuses_one_connection_then_reconnects_after_idle() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = counting_server(Some("500 Internal Server Error")).await;
        let app = app_with_privacy_policy(privacy_policy("openai_codex")).await;
        let id = "codex-reuse".to_owned();
        let session = Arc::new(tokio::sync::Mutex::new(ChatSession::new(id.clone())));
        app.chat
            .sessions
            .write()
            .await
            .insert(id.clone(), session.clone());
        CODEX_WS_IDLE_OVERRIDE
            .scope(Duration::from_millis(300), async {
                let (first, _, _) = codex_ws_test_spawn(
                    app.clone(),
                    &listener,
                    &http,
                    Some(id.clone()),
                    None,
                    None,
                );
                let mut socket = codex_ws_test_accept(&listener).await;
                codex_ws_test_begin(&mut socket).await;
                codex_ws_test_complete(&mut socket, "first", 1).await;
                assert!(first.await.unwrap().0.is_ok());
                let (second, _, _) = codex_ws_test_spawn(
                    app.clone(),
                    &listener,
                    &http,
                    Some(id.clone()),
                    None,
                    None,
                );
                tokio::select! {
                    biased;
                    _ = listener.accept() => panic!("second turn must reuse the socket"),
                    request = codex_ws_test_recv(&mut socket) => {
                        assert!(request.get("generate").is_none());
                        assert_eq!(request["previous_response_id"], "first");
                    }
                }
                codex_ws_test_complete(&mut socket, "second", 1).await;
                assert!(second.await.unwrap().0.is_ok());
                assert!(tokio::time::timeout(CODEX_WS_TEST_TIMEOUT, socket.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap()
                    .is_close());
                tokio::time::timeout(CODEX_WS_TEST_TIMEOUT, async {
                    loop {
                        let exited = session
                            .lock()
                            .await
                            .openai_codex_websocket
                            .worker
                            .as_ref()
                            .and_then(|worker| worker.thread.as_ref())
                            .is_some_and(|thread| thread.is_finished());
                        if exited {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("idle worker thread must exit, not poll");
                let (third, _, _) =
                    codex_ws_test_spawn(app.clone(), &listener, &http, Some(id), None, None);
                let mut socket = codex_ws_test_accept(&listener).await;
                codex_ws_test_begin(&mut socket).await;
                codex_ws_test_complete(&mut socket, "third", 1).await;
                assert!(third.await.unwrap().0.is_ok());
                let jobs = session
                    .lock()
                    .await
                    .openai_codex_websocket
                    .worker
                    .as_ref()
                    .unwrap()
                    .jobs
                    .clone();
                session.lock().await.openai_codex_websocket = Default::default();
                tokio::time::timeout(CODEX_WS_TEST_TIMEOUT, jobs.closed())
                    .await
                    .unwrap();
                assert!(tokio::time::timeout(CODEX_WS_TEST_TIMEOUT, socket.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap()
                    .is_close());
            })
            .await;
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn codex_websocket_dropped_result_receiver_releases_socket() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = counting_server(Some("500 Internal Server Error")).await;
        let (task, first_content, _) = codex_ws_test_request(&listener, &http, None, None).await;
        let mut websocket = codex_ws_test_accept(&listener).await;
        codex_ws_test_begin(&mut websocket).await;
        codex_ws_test_delta(&mut websocket, "partial").await;
        assert_eq!(
            tokio::time::timeout(CODEX_WS_TEST_TIMEOUT, first_content)
                .await
                .unwrap()
                .unwrap(),
            "partial"
        );

        task.abort();
        assert!(matches!(task.await, Err(error) if error.is_cancelled()));
        let frame = tokio::time::timeout(Duration::from_secs(1), websocket.next())
            .await
            .expect("an abandoned caller must release the socket without provider completion");
        assert!(frame.is_none_or(|frame| frame.map_or(true, |frame| frame.is_close())));
        assert_eq!(http.hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn codex_websocket_stop_during_streaming_releases_socket() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = counting_server(Some("500 Internal Server Error")).await;
        let flag = Arc::new(AtomicBool::new(false));
        let token = tokio_util::sync::CancellationToken::new();
        let (task, first_content, activity) =
            codex_ws_test_request(&listener, &http, Some((flag.clone(), token.clone())), None)
                .await;
        let mut websocket = codex_ws_test_accept(&listener).await;
        codex_ws_test_begin(&mut websocket).await;
        codex_ws_test_send(&mut websocket, json!({"type": "keepalive"})).await;
        tokio::time::timeout(CODEX_WS_TEST_TIMEOUT, activity.notified())
            .await
            .expect("non-visible activity must reach the idle watchdog");
        codex_ws_test_delta(&mut websocket, "partial").await;
        assert_eq!(
            tokio::time::timeout(CODEX_WS_TEST_TIMEOUT, first_content)
                .await
                .unwrap()
                .unwrap(),
            "partial"
        );
        flag.store(true, Ordering::SeqCst);
        token.cancel();

        let (result, collector) = tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("Stop must interrupt the stream, not wait for provider completion")
            .unwrap();
        let error = result.err().expect("the stopped request must fail");
        assert_eq!(error.message, ABORT_ERROR_MESSAGE);
        assert!(error.partial_output_emitted);
        assert_eq!(collector.content_deltas(), vec!["partial"]);
        tokio::time::timeout(Duration::from_secs(1), async {
            assert!(websocket
                .next()
                .await
                .is_none_or(|frame| frame.map_or(true, |message| message.is_close())));
            while Arc::strong_count(&flag) > 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the worker must release the socket and abort state");
        assert_eq!(http.hits.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn ollama_ndjson_handles_split_and_multiple_lines() {
        let adapter = get_adapter(crate::llm::WireFormat::OllamaNative);
        let mut accumulators = vec![ChoiceAccumulator::default()];
        let mut collector = ReplayCollector::default();
        let mut pending = Vec::new();

        let done = process_ndjson_bytes(
            adapter,
            "",
            &mut pending,
            br#"{"message":{"content":"Hel"#,
            &mut accumulators,
            &mut collector,
        )
        .unwrap();
        assert!(!done);
        assert!(collector.events.is_empty());

        let done = process_ndjson_bytes(
            adapter,
            "",
            &mut pending,
            br#"lo"}}
{"message":{"content":"!"}}
{"prompt_eval_count":7,"eval_count":3,"done":true}
"#,
            &mut accumulators,
            &mut collector,
        )
        .unwrap();

        assert!(done);
        assert_eq!(accumulators[0].content, "Hello!");
        let usage = accumulators[0].usage.as_ref().unwrap();
        assert_eq!(usage.prompt_tokens, 7);
        assert_eq!(usage.completion_tokens, 3);
        assert!(pending.is_empty());
    }

    #[test]
    fn ollama_ndjson_malformed_line_is_fatal() {
        let adapter = get_adapter(crate::llm::WireFormat::OllamaNative);
        let mut accumulators = vec![ChoiceAccumulator::default()];
        let mut collector = ReplayCollector::default();
        let mut pending = Vec::new();

        let err = process_ndjson_bytes(
            adapter,
            "",
            &mut pending,
            b"not-json\n",
            &mut accumulators,
            &mut collector,
        )
        .unwrap_err()
        .into_message();

        assert!(err.contains("Malformed stream chunk"));
        assert!(collector.events.is_empty());
    }

    #[test]
    fn ollama_ndjson_oversized_complete_line_is_fatal() {
        let adapter = get_adapter(crate::llm::WireFormat::OllamaNative);
        let mut accumulators = vec![ChoiceAccumulator::default()];
        let mut collector = ReplayCollector::default();
        let mut pending = Vec::new();
        let mut line = vec![b' '; MAX_NDJSON_LINE_BYTES + 1];
        line.push(b'\n');

        let err = process_ndjson_bytes(
            adapter,
            "",
            &mut pending,
            &line,
            &mut accumulators,
            &mut collector,
        )
        .unwrap_err()
        .into_message();

        assert!(err.contains("exceeds"));
        assert!(collector.events.is_empty());
    }

    #[test]
    fn ollama_ndjson_oversized_pending_buffer_is_fatal() {
        let adapter = get_adapter(crate::llm::WireFormat::OllamaNative);
        let mut accumulators = vec![ChoiceAccumulator::default()];
        let mut collector = ReplayCollector::default();
        let mut pending = Vec::new();
        let bytes = vec![b'a'; MAX_NDJSON_LINE_BYTES + 1];

        let err = process_ndjson_bytes(
            adapter,
            "",
            &mut pending,
            &bytes,
            &mut accumulators,
            &mut collector,
        )
        .unwrap_err()
        .into_message();

        assert!(err.contains("exceeds"));
        assert!(collector.events.is_empty());
    }

    #[test]
    fn ollama_ndjson_processes_final_line_without_newline() {
        let adapter = get_adapter(crate::llm::WireFormat::OllamaNative);
        let mut accumulators = vec![ChoiceAccumulator::default()];
        let mut collector = ReplayCollector::default();
        let mut pending = Vec::new();

        process_ndjson_bytes(
            adapter,
            "",
            &mut pending,
            br#"{"message":{"content":"done"}}"#,
            &mut accumulators,
            &mut collector,
        )
        .unwrap();
        assert_eq!(accumulators[0].content, "");

        let done = process_ndjson_eof(adapter, "", &mut pending, &mut accumulators, &mut collector)
            .unwrap();

        assert!(!done);
        assert_eq!(accumulators[0].content, "done");
        assert!(pending.is_empty());
    }

    #[test]
    fn test_merge_usage_cache_read_appears_later() {
        let prev = ChatUsage {
            prompt_tokens: 1500,
            completion_tokens: 100,
            total_tokens: 1600,
            cache_creation_tokens: None,
            cache_read_tokens: None,
            metering_usd: None,
        };

        let incoming = ChatUsage {
            prompt_tokens: 500,
            completion_tokens: 200,
            total_tokens: 1700,
            cache_creation_tokens: None,
            cache_read_tokens: Some(1000),
            metering_usd: None,
        };

        let merged = merge_usage(Some(prev), incoming);

        assert_eq!(merged.prompt_tokens, 500);
        assert_eq!(merged.completion_tokens, 200);
        assert_eq!(merged.cache_read_tokens, Some(1000));
        assert_eq!(merged.total_tokens, 1700);
    }

    #[test]
    fn test_merge_usage_prompt_increases_normally() {
        let prev = ChatUsage {
            prompt_tokens: 500,
            completion_tokens: 100,
            total_tokens: 600,
            cache_creation_tokens: None,
            cache_read_tokens: Some(1000),
            metering_usd: None,
        };

        let incoming = ChatUsage {
            prompt_tokens: 600,
            completion_tokens: 150,
            total_tokens: 750,
            cache_creation_tokens: None,
            cache_read_tokens: Some(1000),
            metering_usd: None,
        };

        let merged = merge_usage(Some(prev), incoming);

        assert_eq!(merged.prompt_tokens, 600);
        assert_eq!(merged.completion_tokens, 150);
    }

    #[test]
    fn test_merge_usage_metering_incoming_wins() {
        use crate::call_validation::MeteringUsd;

        let prev = ChatUsage {
            prompt_tokens: 500,
            completion_tokens: 200,
            total_tokens: 700,
            cache_creation_tokens: None,
            cache_read_tokens: None,
            metering_usd: Some(MeteringUsd {
                prompt_usd: 0.001,
                generated_usd: 0.002,
                cache_read_usd: None,
                cache_creation_usd: None,
                total_usd: 0.003,
            }),
        };

        let incoming = ChatUsage {
            prompt_tokens: 500,
            completion_tokens: 300,
            total_tokens: 800,
            cache_creation_tokens: None,
            cache_read_tokens: None,
            metering_usd: Some(MeteringUsd {
                prompt_usd: 0.002,
                generated_usd: 0.004,
                cache_read_usd: None,
                cache_creation_usd: None,
                total_usd: 0.006,
            }),
        };

        let merged = merge_usage(Some(prev), incoming);

        assert!(merged.metering_usd.is_some());
        assert_eq!(merged.metering_usd.unwrap().total_usd, 0.006);
    }

    #[test]
    fn test_signature_delta_concatenation() {
        // Anthropic sends a single signature_delta per thinking block.
        // Some proxies may emit multiple updates; signature must be treated as
        // an opaque integrity token, so the latest update must replace the prior.
        let mut blocks = vec![json!({
            "index": 0,
            "type": "thinking",
        })];

        // First signature chunk
        merge_thinking_blocks(
            &mut blocks,
            vec![json!({
                "index": 0,
                "type": "thinking",
                "signature": "abc"
            })],
        );
        assert_eq!(blocks[0]["signature"].as_str().unwrap(), "abc");

        // Second signature chunk — should replace, not concatenate
        merge_thinking_blocks(
            &mut blocks,
            vec![json!({
                "index": 0,
                "type": "thinking",
                "signature": "def"
            })],
        );
        assert_eq!(
            blocks[0]["signature"].as_str().unwrap(),
            "def",
            "Signature updates must replace, not concatenate"
        );

        // Third chunk
        merge_thinking_blocks(
            &mut blocks,
            vec![json!({
                "index": 0,
                "type": "thinking",
                "signature": "ghi"
            })],
        );
        assert_eq!(
            blocks[0]["signature"].as_str().unwrap(),
            "ghi",
            "Latest signature update must win"
        );
    }

    #[test]
    fn test_merge_thinking_blocks_dedupe_by_index() {
        let mut dst = vec![json!({"index": 0, "type": "thinking", "signature": "sig_v1"})];

        merge_thinking_blocks(
            &mut dst,
            vec![json!({"index": 0, "type": "thinking", "signature": "sig_v2"})],
        );

        assert_eq!(dst.len(), 1, "Same (type, index) should dedupe");
        assert_eq!(
            dst[0]["signature"], "sig_v2",
            "Signature should be updated to latest"
        );
    }

    #[test]
    fn test_merge_litellm_thinking_block_enriches_final_fields() {
        let mut dst = vec![json!({
            "index": 0,
            "type": "thinking",
            "thinking": "",
            "signature": "sig_partial",
            "provider_metadata": {"opaque": "old"},
            "retained_extension": "keep"
        })];

        merge_thinking_blocks(
            &mut dst,
            vec![json!({
                "index": 0,
                "type": "thinking",
                "thinking": "Final LiteLLM reasoning text",
                "signature": "sig_final",
                "provider_metadata": {"opaque": "final", "version": 2},
                "provider_extension": "opaque-value",
                "retained_extension": null
            })],
        );

        assert_eq!(dst.len(), 1, "Matched block must be updated in place");
        assert_eq!(dst[0]["thinking"], "Final LiteLLM reasoning text");
        assert_eq!(dst[0]["signature"], "sig_final");
        assert_eq!(
            dst[0]["provider_metadata"],
            json!({"opaque": "final", "version": 2})
        );
        assert_eq!(dst[0]["provider_extension"], "opaque-value");
        assert_eq!(dst[0]["retained_extension"], "keep");
    }

    #[test]
    fn test_merge_thinking_blocks_different_indices_kept() {
        let mut dst = Vec::new();

        merge_thinking_blocks(
            &mut dst,
            vec![
                json!({"index": 0, "type": "thinking", "signature": "sig1"}),
                json!({"index": 4, "type": "thinking", "signature": "sig2"}),
            ],
        );

        assert_eq!(
            dst.len(),
            2,
            "Different indices should produce separate blocks"
        );
    }

    #[test]
    fn test_merge_thinking_blocks_dedupe_by_signature_no_index() {
        // LiteLLM blocks often have no index — dedupe by (type, signature)
        let mut dst = vec![json!({"type": "thinking", "thinking": "text", "signature": "sig_abc"})];

        merge_thinking_blocks(
            &mut dst,
            vec![json!({"type": "thinking", "thinking": "text", "signature": "sig_abc"})],
        );

        assert_eq!(
            dst.len(),
            1,
            "Same (type, signature) without index should dedupe"
        );
    }

    #[test]
    fn test_merge_thinking_blocks_different_types_same_index_not_deduped() {
        let mut dst = vec![json!({"index": 0, "type": "thinking", "signature": "sig1"})];

        merge_thinking_blocks(
            &mut dst,
            vec![json!({"index": 0, "type": "redacted_thinking", "data": "encrypted"})],
        );

        assert_eq!(
            dst.len(),
            2,
            "Different types at same index should not dedupe"
        );
    }

    #[test]
    fn test_merge_thinking_blocks_signature_added_to_existing() {
        // First block has no signature, second adds it
        let mut dst = vec![json!({"index": 0, "type": "thinking"})];

        merge_thinking_blocks(
            &mut dst,
            vec![json!({"index": 0, "type": "thinking", "signature": "sig_new"})],
        );

        assert_eq!(dst.len(), 1);
        assert_eq!(
            dst[0]["signature"], "sig_new",
            "Signature should be added to existing block"
        );
    }

    #[test]
    fn test_merge_thinking_blocks_dedupe_by_id() {
        let mut dst = vec![json!({"id": "block_1", "type": "thinking", "signature": "sig_old"})];

        merge_thinking_blocks(
            &mut dst,
            vec![json!({"id": "block_1", "type": "thinking", "signature": "sig_new"})],
        );

        assert_eq!(dst.len(), 1, "Same id should dedupe");
        assert_eq!(dst[0]["signature"], "sig_new");
    }

    #[test]
    fn test_merge_thinking_blocks_same_id_enriches_sparse_reasoning() {
        // OpenAI Responses: an early sparse reasoning item (id only) must be enriched
        // by the later complete object, and remain exactly one block.
        let mut dst = vec![json!({"id": "rs_1", "type": "reasoning", "summary": []})];

        merge_thinking_blocks(
            &mut dst,
            vec![json!({
                "id": "rs_1",
                "type": "reasoning",
                "encrypted_content": "gAAAA",
                "summary": [{"type": "summary_text", "text": "Complete summary"}]
            })],
        );

        assert_eq!(dst.len(), 1, "Same id must remain exactly one block");
        assert_eq!(dst[0]["encrypted_content"], "gAAAA");
        assert_eq!(
            dst[0]["summary"][0]["text"], "Complete summary",
            "Sparse block must be enriched by the later complete object"
        );
    }

    #[test]
    fn test_two_reasoning_items_same_summary_index_stay_distinct() {
        // Two distinct reasoning item keys both derived with summary_index=0.
        // Each must be present once, in first-seen order.
        let mut acc = ChoiceAccumulator::default();
        let mut ops = Vec::new();
        push_keyed_reasoning_delta(
            &mut acc,
            &mut ops,
            "First item summary".into(),
            "item:rs_a#s0".into(),
        );
        push_keyed_reasoning_delta(
            &mut acc,
            &mut ops,
            "Second item summary".into(),
            "item:rs_b#s0".into(),
        );

        let joined = joined_keyed_reasoning(&acc);
        assert_eq!(joined, "First item summary\n\nSecond item summary");
        assert_eq!(joined.matches("First item summary").count(), 1);
        assert_eq!(joined.matches("Second item summary").count(), 1);
    }

    #[test]
    fn test_keyed_reasoning_replay_replaces_not_duplicates() {
        // A sequential-cutoff replay finalizes the same key with the full text.
        // The visible joined text must be replaced, not duplicated.
        let mut acc = ChoiceAccumulator::default();
        let mut ops = Vec::new();
        push_keyed_reasoning_delta(
            &mut acc,
            &mut ops,
            "**Checking parser**".into(),
            "item:rs_a#s0".into(),
        );
        finalize_keyed_reasoning(
            &mut acc,
            &mut ops,
            "**Checking parser**\n\nThe completed reasoning body.".into(),
            "item:rs_a#s0".into(),
        );

        let joined = joined_keyed_reasoning(&acc);
        assert_eq!(
            joined,
            "**Checking parser**\n\nThe completed reasoning body."
        );
        assert_eq!(joined.matches("Checking parser").count(), 1);

        // A later replayed delta for the finalized key must not clobber it.
        push_keyed_reasoning_delta(
            &mut acc,
            &mut ops,
            "**Checking parser**".into(),
            "item:rs_a#s0".into(),
        );
        assert_eq!(
            joined_keyed_reasoning(&acc),
            "**Checking parser**\n\nThe completed reasoning body.",
            "Replayed delta must not clobber finalized keyed reasoning"
        );
    }

    #[test]
    fn test_keyed_reasoning_duplicate_finalization_is_noop() {
        // Same authoritative content arriving twice (summary-text done + completed item)
        // must not emit a redundant SetReasoning.
        let mut acc = ChoiceAccumulator::default();
        let mut ops = Vec::new();
        finalize_keyed_reasoning(
            &mut acc,
            &mut ops,
            "Authoritative summary".into(),
            "item:rs_a#s0".into(),
        );
        let ops_after_first = ops.len();
        finalize_keyed_reasoning(
            &mut acc,
            &mut ops,
            "Authoritative summary".into(),
            "item:rs_a#s0".into(),
        );
        assert_eq!(
            ops.len(),
            ops_after_first,
            "Duplicate identical finalization must be a no-op"
        );
    }

    #[test]
    fn test_responses_reasoning_event_sequence_stays_unique_and_survives_completion() {
        let adapter = get_adapter(WireFormat::OpenaiResponses);
        let mut accumulators = vec![ChoiceAccumulator::default()];
        let mut collector = ReplayCollector::default();
        let summaries = [
            ("rs_a", 0, "Analyzing search performance"),
            ("rs_b", 1, "Diagnosing redundant file reading"),
            ("rs_c", 2, "Analyzing search performance"),
            ("rs_d", 3, "Diagnosing redundant file reading"),
        ];

        for (item_id, output_index, text) in summaries {
            let delta = json!({
                "type": "response.reasoning_summary_text.delta",
                "item_id": item_id,
                "output_index": output_index,
                "summary_index": 0,
                "delta": text
            });
            let done = json!({
                "type": "response.reasoning_summary_text.done",
                "item_id": item_id,
                "output_index": output_index,
                "summary_index": 0,
                "text": text
            });

            assert!(!process_stream_event_data(
                adapter,
                "",
                &delta.to_string(),
                &mut accumulators,
                &mut collector,
                true,
            )
            .unwrap());
            assert!(!process_stream_event_data(
                adapter,
                "",
                &done.to_string(),
                &mut accumulators,
                &mut collector,
                true,
            )
            .unwrap());
            assert!(accumulators[0].reasoning.matches(text).count() <= 1);
        }

        assert_eq!(
            accumulators[0].reasoning,
            "Analyzing search performance\n\nDiagnosing redundant file reading"
        );

        let completed = json!({
            "type": "response.completed",
            "response": {
                "status": "completed",
                "output": [
                    {"id": "rs_a", "type": "reasoning", "summary": [{"type": "summary_text", "text": "Analyzing search performance"}], "encrypted_content": "encrypted-a"},
                    {"id": "rs_b", "type": "reasoning", "summary": [{"type": "summary_text", "text": "Diagnosing redundant file reading"}], "encrypted_content": "encrypted-b"},
                    {"id": "rs_c", "type": "reasoning", "summary": [{"type": "summary_text", "text": "Analyzing search performance"}], "encrypted_content": "encrypted-c"},
                    {"id": "rs_d", "type": "reasoning", "summary": [{"type": "summary_text", "text": "Diagnosing redundant file reading"}], "encrypted_content": "encrypted-d"}
                ]
            }
        });

        assert!(process_stream_event_data(
            adapter,
            "",
            &completed.to_string(),
            &mut accumulators,
            &mut collector,
            true,
        )
        .unwrap());

        let results = finalize_accumulators(accumulators, &mut collector);
        assert_eq!(
            results[0].reasoning,
            "Analyzing search performance\n\nDiagnosing redundant file reading"
        );
        assert_eq!(results[0].thinking_blocks.len(), 4);
    }

    #[test]
    fn responses_final_text_recovers_only_missing_suffix() {
        let completed = json!({
            "type": "response.completed",
            "response": {"status": "completed", "output": [
                {"type": "reasoning", "id": "rs_1", "summary": [],
                 "content": [{"type": "reasoning_text", "text": "private"}]},
                {"type": "message", "role": "assistant", "content": [
                    {"type": "output_text", "text": "Café, "},
                    {"type": "output_text", "text": "ready."}
                ]},
                {"type": "message", "role": "assistant", "content": [
                    {"type": "refusal", "refusal": " I can’t do more."}
                ]}
            ]}
        });
        for (prefix, expected) in [
            ("", "Café, ready. I can’t do more."),
            ("Café, rea", "Café, ready. I can’t do more."),
            (
                "Café, ready. I can’t do more.",
                "Café, ready. I can’t do more.",
            ),
            ("Different text", "Different text"),
        ] {
            let adapter = get_adapter(WireFormat::OpenaiResponses);
            let mut accumulators = vec![ChoiceAccumulator::default()];
            let mut collector = ReplayCollector::default();
            if !prefix.is_empty() {
                let delta = json!({"type": "response.output_text.delta", "delta": prefix});
                assert!(!process_stream_event_data(
                    adapter,
                    "",
                    &delta.to_string(),
                    &mut accumulators,
                    &mut collector,
                    true,
                )
                .unwrap());
                assert_eq!(accumulators[0].content, prefix);
            }
            assert!(process_stream_event_data(
                adapter,
                "",
                &completed.to_string(),
                &mut accumulators,
                &mut collector,
                true,
            )
            .unwrap());
            let results = finalize_accumulators(accumulators, &mut collector);
            let streamed = collector
                .events
                .into_iter()
                .filter_map(|event| match event {
                    CollectorReplayEvent::DeltaOps(_, ops) => Some(ops),
                    _ => None,
                })
                .flatten()
                .filter_map(|op| match op {
                    DeltaOp::AppendContent {
                        text,
                    } => Some(text),
                    _ => None,
                })
                .collect::<String>();
            assert_eq!(results[0].content, expected, "prefix: {prefix:?}");
            assert_eq!(streamed, expected, "prefix: {prefix:?}");
        }
    }

    #[test]
    fn test_responses_completion_only_restores_safe_reasoning_summary() {
        let adapter = get_adapter(WireFormat::OpenaiResponses);
        let mut accumulators = vec![ChoiceAccumulator::default()];
        let mut collector = ReplayCollector::default();
        let completed = json!({
            "type": "response.completed",
            "response": {
                "status": "completed",
                "output": [{
                    "id": "rs_final",
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "Final visible summary"}],
                    "content": [{"type": "reasoning_text", "text": "raw private reasoning"}],
                    "encrypted_content": "encrypted-private-content"
                }]
            }
        });

        assert!(process_stream_event_data(
            adapter,
            "",
            &completed.to_string(),
            &mut accumulators,
            &mut collector,
            true,
        )
        .unwrap());

        let results = finalize_accumulators(accumulators, &mut collector);
        assert_eq!(results[0].reasoning, "Final visible summary");
        assert!(!results[0].reasoning.contains("raw private reasoning"));
        assert!(!results[0].reasoning.contains("encrypted-private-content"));
    }

    #[test]
    fn test_merge_thinking_blocks_no_key_never_dedupes() {
        // Blocks with no id, no index, no signature always append
        let mut dst = vec![json!({"type": "thinking", "thinking": "text1"})];

        merge_thinking_blocks(
            &mut dst,
            vec![json!({"type": "thinking", "thinking": "text2"})],
        );

        assert_eq!(
            dst.len(),
            2,
            "Blocks with no dedup key should always append"
        );
    }

    #[test]
    fn gemini_split_tool_calls_replay_in_order_with_the_original_signature() {
        use crate::call_validation::ChatContent;

        let adapter = get_adapter(WireFormat::GoogleCloudCode);
        let mut accumulators = vec![ChoiceAccumulator::default()];
        let mut collector = ReplayCollector::default();
        let parts = [
            json!({"text": "Checking", "thoughtSignature": "signed-text"}),
            json!({"functionCall": {"name": "get_goal", "args": {}}, "thoughtSignature": "signed-call"}),
            json!({"functionCall": {"name": "python", "args": {"code": "print(1)"}}}),
        ];
        for part in &parts {
            let chunk = json!({"response": {"candidates": [{"content": {"parts": [part]}}]}});
            assert!(!process_stream_event_data(
                adapter,
                "",
                &chunk.to_string(),
                &mut accumulators,
                &mut collector,
                true,
            )
            .unwrap());
        }
        let final_choice = finalize_accumulators(accumulators, &mut collector).remove(0);
        let calls: Vec<_> = final_choice
            .tool_calls_raw
            .iter()
            .map(|call| normalize_tool_call(call).unwrap())
            .collect();
        assert_eq!(
            calls
                .iter()
                .map(|call| call.function.name.as_str())
                .collect::<Vec<_>>(),
            ["get_goal", "python"]
        );
        assert_ne!(calls[0].id, calls[1].id);

        let first_id = calls[0].id.clone();
        let second_id = calls[1].id.clone();
        let results: Vec<_> = calls
            .iter()
            .map(|call| ChatMessage {
                role: "tool".into(),
                tool_call_id: call.id.clone(),
                content: ChatContent::SimpleText(format!("{} result", call.function.name)),
                ..Default::default()
            })
            .collect();
        let mut messages = vec![ChatMessage {
            role: "assistant".into(),
            content: ChatContent::SimpleText(final_choice.content),
            tool_calls: Some(calls),
            extra: final_choice.extra,
            ..Default::default()
        }];
        messages.extend(results);
        let mut settings = adapter_settings(&model_record("google_antigravity"));
        settings.extra_headers.insert(
            "x-refact-internal-cloudcode-project".into(),
            "test-project".into(),
        );
        let body = adapter
            .build_http(&LlmRequest::new("model".into(), messages), &settings)
            .unwrap()
            .body;
        let contents = &body["request"]["contents"];
        assert_eq!(contents[0], json!({"role": "model", "parts": parts}));
        assert_eq!(
            contents[1],
            json!({"role": "user", "parts": [
                {"functionResponse": {"id": first_id, "name": "get_goal", "response": {"result": "get_goal result"}}},
                {"functionResponse": {"id": second_id, "name": "python", "response": {"result": "python result"}}},
            ]})
        );
    }

    #[test]
    fn merge_extra_appends_google_cloud_code_parts_across_chunks() {
        let adapter = get_adapter(WireFormat::GoogleCloudCode);
        let mut accumulators = vec![ChoiceAccumulator::default()];
        let mut collector = ReplayCollector::default();
        let first = json!({
            "response": {"candidates": [{"content": {"parts": [{"text": "first"}]}}]}
        });
        let second = json!({
            "response": {"candidates": [{"content": {"parts": [{"text": "second"}]}}]}
        });

        assert!(!process_stream_event_data(
            adapter,
            "",
            &first.to_string(),
            &mut accumulators,
            &mut collector,
            true,
        )
        .unwrap());
        assert!(!process_stream_event_data(
            adapter,
            "",
            &second.to_string(),
            &mut accumulators,
            &mut collector,
            true,
        )
        .unwrap());

        assert_eq!(
            accumulators[0].extra["_google_cloud_code_parts"],
            json!([{"text": "first"}, {"text": "second"}])
        );
    }

    #[test]
    fn test_route_append_content_with_think_tags_single_chunk() {
        let mut acc = ChoiceAccumulator::default();
        let mut ops = Vec::new();

        route_append_content_with_think_tags(
            &mut acc,
            &mut ops,
            "before <think>secret</think> after".to_string(),
            None,
        );

        assert_eq!(acc.content, "before  after");
        assert_eq!(acc.reasoning, "secret");
        assert_eq!(ops.len(), 3);
        assert!(matches!(&ops[0], DeltaOp::AppendContent { text } if text == "before "));
        assert!(matches!(&ops[1], DeltaOp::AppendReasoning { text } if text == "secret"));
        assert!(matches!(&ops[2], DeltaOp::AppendContent { text } if text == " after"));
    }

    #[test]
    fn test_route_append_content_with_think_tags_split_open_and_close() {
        let mut acc = ChoiceAccumulator::default();
        let mut ops = Vec::new();

        route_append_content_with_think_tags(&mut acc, &mut ops, "before <thi".to_string(), None);
        route_append_content_with_think_tags(&mut acc, &mut ops, "nk>secret</th".to_string(), None);
        route_append_content_with_think_tags(&mut acc, &mut ops, "ink> after".to_string(), None);

        assert_eq!(acc.content, "before  after");
        assert_eq!(acc.reasoning, "secret");
        assert!(!acc.inside_think_tag);
        assert!(acc.pending_think_parse.is_empty());
    }

    #[test]
    fn test_route_append_content_with_think_tags_case_insensitive() {
        let mut acc = ChoiceAccumulator::default();
        let mut ops = Vec::new();

        route_append_content_with_think_tags(
            &mut acc,
            &mut ops,
            "A<THINK>B</THINK>C".to_string(),
            None,
        );

        assert_eq!(acc.content, "AC");
        assert_eq!(acc.reasoning, "B");
    }

    #[test]
    fn test_flush_pending_think_parse_outside_think_keeps_text() {
        let mut acc = ChoiceAccumulator::default();
        let mut ops = Vec::new();

        route_append_content_with_think_tags(&mut acc, &mut ops, "hello <thi".to_string(), None);
        flush_pending_think_parse(&mut acc, &mut ops);

        assert_eq!(acc.content, "hello <thi");
        assert_eq!(acc.reasoning, "");
    }

    #[test]
    fn test_flush_pending_think_parse_inside_think_goes_to_reasoning() {
        let mut acc = ChoiceAccumulator::default();
        let mut ops = Vec::new();

        acc.inside_think_tag = true;
        acc.pending_think_parse = "secret tail".to_string();
        flush_pending_think_parse(&mut acc, &mut ops);

        assert_eq!(acc.content, "");
        assert_eq!(acc.reasoning, "secret tail");
    }

    #[test]
    fn test_route_append_content_with_think_tags_multiple_segments_single_chunk() {
        let mut acc = ChoiceAccumulator::default();
        let mut ops = Vec::new();

        route_append_content_with_think_tags(
            &mut acc,
            &mut ops,
            "a <think>x</think> b <think>y</think> c".to_string(),
            None,
        );

        assert_eq!(acc.content, "a  b  c");
        assert_eq!(acc.reasoning, "xy");
    }

    #[test]
    fn test_route_append_content_with_think_tags_close_without_open_is_content() {
        let mut acc = ChoiceAccumulator::default();
        let mut ops = Vec::new();

        route_append_content_with_think_tags(&mut acc, &mut ops, "a </think> b".to_string(), None);

        assert_eq!(acc.content, "a </think> b");
        assert_eq!(acc.reasoning, "");
    }

    #[test]
    fn test_handle_append_content_delta_indexed_keeps_tags_as_content() {
        let mut acc = ChoiceAccumulator::default();
        let mut ops = Vec::new();

        handle_append_content_delta(
            &mut acc,
            &mut ops,
            "before <think>secret</think> after".to_string(),
            Some(4),
        );

        assert_eq!(acc.content, "before <think>secret</think> after");
        assert_eq!(acc.reasoning, "");
        assert_eq!(
            acc.content_per_block.get(&4).map(|s| s.as_str()),
            Some("before <think>secret</think> after")
        );
    }

    fn controlled_budget(max_retries: u32) -> Arc<refact_core::recovery::RecoveryBudget> {
        Arc::new(refact_core::recovery::RecoveryBudget::new(
            refact_core::recovery::RecoveryPolicy {
                mode: refact_core::recovery::RecoveryMode::Transient,
                max_retries,
                delay_ms: 0,
                total_timeout_ms: 60_000,
            },
        ))
    }

    struct CountingServer {
        endpoint: String,
        hits: Arc<std::sync::atomic::AtomicUsize>,
        received: Arc<tokio::sync::Notify>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for CountingServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn counting_server(status: Option<&'static str>) -> CountingServer {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let received = Arc::new(tokio::sync::Notify::new());
        let server_hits = hits.clone();
        let server_received = received.clone();
        let task = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    result = listener.accept() => {
                        let Ok((mut socket, _)) = result else { return; };
                        let server_hits = server_hits.clone();
                        let server_received = server_received.clone();
                        connections.spawn(async move {
                            let mut request = Vec::new();
                            let mut chunk = [0u8; 4096];
                            loop {
                                let count = socket.read(&mut chunk).await.unwrap_or(0);
                                if count == 0 { return; }
                                request.extend_from_slice(&chunk[..count]);
                                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                                    break;
                                }
                            }
                            server_hits.fetch_add(1, Ordering::SeqCst);
                            server_received.notify_one();
                            match status {
                                Some(status) => {
                                    let body = r#"{"error":{"message":"rejected"}}"#;
                                    let response = format!(
                                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                        body.len()
                                    );
                                    let _ = socket.write_all(response.as_bytes()).await;
                                }
                                None => std::future::pending::<()>().await,
                            }
                        });
                    }
                    _ = connections.join_next(), if !connections.is_empty() => {}
                }
            }
        });
        CountingServer {
            endpoint: format!("http://{address}/v1/chat/completions"),
            hits,
            received,
            task,
        }
    }

    pub(super) fn controlled_params(
        model: &BaseModelRecord,
        budget: Option<Arc<refact_core::recovery::RecoveryBudget>>,
        abort: Option<(Arc<AtomicBool>, tokio_util::sync::CancellationToken)>,
    ) -> StreamRunParams {
        StreamRunParams {
            llm_request: LlmRequest::new(
                model.id.clone(),
                vec![ChatMessage::new("user".to_string(), "hello".to_string())],
            ),
            model_rec: model.clone(),
            chat_id: None,
            allow_websocket: false,
            abort_flag: abort.as_ref().map(|(flag, _)| flag.clone()),
            abort_token: abort.map(|(_, notify)| notify),
            supports_tools: false,
            supports_reasoning: false,
            reasoning_type: None,
            supports_temperature: true,
            recovery_budget: budget,
            goal_run: None,
        }
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn sse_transient_failure_recovers_only_before_visible_output() {
        use tokio::io::AsyncWriteExt;
        for visible in [true, false] {
            let provider = "recovery-visible-fixture";
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut model = model_record(provider);
            model.wire_format = WireFormat::AnthropicMessages;
            model.endpoint = format!("http://{}/", listener.local_addr().unwrap());
            let app = app_with_privacy_policy(privacy_policy(provider)).await;
            let budget = controlled_budget(2);
            let session = Arc::new(tokio::sync::Mutex::new(ChatSession::new(format!(
                "visible-{visible}"
            ))));
            session.lock().await.recovery_budget = Some(budget.clone());
            let request = async {
                let mut collector = ReplayCollector::default();
                let error = run_llm_stream(
                    app.clone(),
                    controlled_params(&model, Some(budget.clone()), None),
                    &mut collector,
                )
                .await
                .err()
                .expect("the SSE error must surface");
                assert!(error.retry_decision().is_retryable_transient());
                assert_eq!(error.partial_output_emitted, visible);
                if crate::chat::recovery::handle_failure(&app, &session, &error).await {
                    run_llm_stream(
                        app,
                        controlled_params(&model, Some(budget.clone()), None),
                        &mut collector,
                    )
                    .await
                    .ok()
                    .expect("pre-output retry should succeed");
                }
            };
            let server = async {
                for attempt in 0..if visible { 1 } else { 2 } {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    crate::chat::generation_retry_fixture::read_provider_request(&mut socket).await;
                    let mut events = String::from("data: {\"type\":\"message_start\",\"message\":{\"role\":\"assistant\",\"usage\":{\"input_tokens\":17,\"output_tokens\":1}}}\n\n");
                    if visible || attempt == 1 {
                        events.push_str("data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"visible\"}}\n\n");
                    }
                    if attempt == 0 {
                        events.push_str("data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"provider temporarily overloaded\"}}\n\n");
                    } else {
                        events.push_str("data: {\"type\":\"message_stop\"}\n\n");
                    }
                    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{events}", events.len()).as_bytes()).await.unwrap();
                }
            };
            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(request, server)
            })
            .await
            .unwrap();
            assert_eq!(budget.sends_used(), if visible { 1 } else { 2 });
            if visible {
                let session = session.lock().await;
                assert_eq!(
                    session.runtime.recovery.as_ref().unwrap().state,
                    refact_core::recovery::RecoveryState::NeedsAction
                );
                assert!(session
                    .messages
                    .iter()
                    .any(|message| message.role == "error"));
            }
        }
    }

    #[test]
    fn http_request_sends_the_prepared_body_bytes() {
        let body = hyper::body::Bytes::from_static(br#"{"prepared":true}"#);
        let request = build_llm_http_request(
            &reqwest::Client::new(),
            "https://example.invalid/",
            Default::default(),
            body.clone(),
            WireFormat::OpenaiChatCompletions,
        )
        .unwrap();
        let sent = request.body().unwrap().as_bytes().unwrap();
        assert_eq!(sent, body.as_ref());
        assert_eq!(sent.as_ptr(), body.as_ptr(), "must reuse frozen bytes");
        assert_eq!(
            request.headers()[reqwest::header::CONTENT_TYPE],
            "application/json"
        );
    }

    #[tokio::test]
    async fn refused_port_retries_connection_setup_once_without_delay() {
        // Keep an allocated but non-listening port reserved throughout both attempts. Only
        // Linux refuses a connect to a bound but unlistened socket; XNU (macOS) drops the SYN,
        // so elsewhere the port is released, as an exited server leaves it.
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let address = socket.local_addr().unwrap();
        let _reservation = cfg!(target_os = "linux").then_some(socket);
        // A refused connect is reported at once, except on Windows, which resends a SYN that
        // was answered by RST and reports the refusal only after about two seconds. The retry
        // may add nothing to that.
        let refusal = if cfg!(windows) {
            Duration::from_millis(2500)
        } else {
            Duration::ZERO
        };
        let preflight = tokio::time::timeout(
            refusal + Duration::from_secs(1),
            tokio::net::TcpStream::connect(address),
        )
        .await
        .expect("the fixture port must answer a connect promptly")
        .expect_err("the fixture port must not accept a connect");
        assert_eq!(preflight.kind(), std::io::ErrorKind::ConnectionRefused);
        let url = format!("http://{address}/");
        let executions = Arc::new(AtomicU64::new(0));
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let start = Instant::now();
        let outcome = tokio::time::timeout(
            2 * refusal + Duration::from_secs(1),
            CONNECT_EXECUTIONS.scope(
                executions.clone(),
                send_llm_http_request(
                    &client,
                    &url,
                    Default::default(),
                    hyper::body::Bytes::from_static(b"{}"),
                    WireFormat::OpenaiChatCompletions,
                    None,
                    None,
                    None,
                    None,
                    None,
                ),
            ),
        )
        .await
        .expect("both refused connects must finish within a second of their refusals");
        assert!(outcome.is_err());
        assert_eq!(executions.load(Ordering::SeqCst), 2);
        eprintln!("refused-connect elapsed: {:?}", start.elapsed());
    }

    fn header_retry_model(
        provider_id: &str,
        endpoint: String,
        timeout_secs: u64,
    ) -> BaseModelRecord {
        let mut model = model_record(provider_id);
        model.api_key = "controlled-test-key".to_string();
        model.endpoint = endpoint;
        crate::providers::llm_http_retry::insert_llm_http_header_retry_config(
            &mut model.extra_headers,
            true,
            timeout_secs,
        );
        model
    }

    #[tokio::test]
    async fn stale_caps_model_cannot_send_to_a_removed_provider() {
        let server = counting_server(Some("400 Bad Request")).await;
        let app = app_with_privacy_policy(privacy_policy("custom")).await;
        let provider = crate::providers::custom::CustomProvider {
            enabled: true,
            chat_endpoint: server.endpoint.clone(),
            enabled_models: vec!["fixture-model".into()],
            custom_models: HashMap::from([("fixture-model".into(), Default::default())]),
            ..Default::default()
        };
        app.model.providers.write().await.add(Box::new(provider));
        let caps = crate::global_context::refresh_caps_if_needed(&app.gcx, 0)
            .await
            .unwrap();
        let model = &caps.chat_models["custom/fixture-model"].base;
        assert!(model.provider_caps_revision.is_some());
        let run = || async {
            let mut collector = ReplayCollector::default();
            run_llm_stream(
                app.clone(),
                controlled_params(model, None, None),
                &mut collector,
            )
            .await
        };
        let baseline = tokio::time::timeout(Duration::from_secs(5), run())
            .await
            .unwrap();
        assert!(baseline.is_err());
        assert_eq!(server.hits.load(Ordering::SeqCst), 1);

        app.model.providers.write().await.remove("custom");
        crate::providers::http::invalidate_caps(app.gcx.clone()).await;
        let result = tokio::time::timeout(Duration::from_secs(5), run())
            .await
            .unwrap();
        // A removed provider is the one case a lagging model is refused for.
        assert_eq!(result.err().unwrap().message, MODEL_GONE);
        assert_eq!(server.hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn stale_caps_model_dispatches_with_the_committed_provider_after_an_edit() {
        let server = counting_server(Some("400 Bad Request")).await;
        let moved = counting_server(Some("400 Bad Request")).await;
        let app = app_with_privacy_policy(privacy_policy("custom")).await;
        let provider = |endpoint: &str| crate::providers::custom::CustomProvider {
            enabled: true,
            chat_endpoint: endpoint.to_owned(),
            enabled_models: vec!["fixture-model".into()],
            custom_models: HashMap::from([("fixture-model".into(), Default::default())]),
            ..Default::default()
        };
        app.model
            .providers
            .write()
            .await
            .add(Box::new(provider(&server.endpoint)));
        let caps = crate::global_context::refresh_caps_if_needed(&app.gcx, 0)
            .await
            .unwrap();
        let model = caps.chat_models["custom/fixture-model"].base.clone();
        let run = || async {
            let mut collector = ReplayCollector::default();
            run_llm_stream(
                app.clone(),
                controlled_params(&model, None, None),
                &mut collector,
            )
            .await
        };
        {
            let mut registry = app.model.providers.write().await;
            let mut edit = registry.get_mut("custom").unwrap();
            edit.add_custom_model("other-model".into(), Default::default());
        }
        let result = tokio::time::timeout(Duration::from_secs(5), run())
            .await
            .unwrap();
        assert!(result.is_err());
        assert_eq!(
            server.hits.load(Ordering::SeqCst),
            1,
            "an unrelated edit must not refuse"
        );

        app.model
            .providers
            .write()
            .await
            .add(Box::new(provider(&moved.endpoint)));
        let result = tokio::time::timeout(Duration::from_secs(5), run())
            .await
            .unwrap();
        assert!(result.is_err());
        assert_eq!(server.hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            moved.hits.load(Ordering::SeqCst),
            1,
            "dispatch uses the committed endpoint"
        );
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn recovery_controlled_header_timeout_sends_once() {
        let provider_id = "controlled-timeout";
        let server = counting_server(None).await;
        let model = header_retry_model(provider_id, server.endpoint.clone(), 1);
        let app = app_with_privacy_policy(privacy_policy(provider_id)).await;
        let budget = controlled_budget(5);
        let mut collector = ReplayCollector::default();
        let error = tokio::time::timeout(
            Duration::from_secs(10),
            run_llm_stream(
                app,
                controlled_params(&model, Some(budget.clone()), None),
                &mut collector,
            ),
        )
        .await
        .expect("header timeout must bound a silent provider")
        .err()
        .expect("silent provider must fail");
        assert!(error.message.contains("response header timeout"), "{error}");
        assert_eq!(server.hits.load(Ordering::SeqCst), 1);
        assert_eq!(budget.sends_used(), 1);
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn uncontrolled_header_timeout_never_replays_an_ambiguous_send() {
        let provider_id = "uncontrolled-timeout";
        let server = counting_server(None).await;
        let model = header_retry_model(provider_id, server.endpoint.clone(), 1);
        let app = app_with_privacy_policy(privacy_policy(provider_id)).await;
        let mut collector = ReplayCollector::default();
        let error = tokio::time::timeout(
            Duration::from_secs(10),
            run_llm_stream(app, controlled_params(&model, None, None), &mut collector),
        )
        .await
        .expect("the header deadline must terminate a silent provider")
        .err()
        .expect("silent provider must fail");
        assert!(error.message.contains("response header timeout"), "{error}");
        assert_eq!(server.hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn recovery_controlled_stop_during_send_interrupts_the_request() {
        let provider_id = "controlled-stop";
        let server = counting_server(None).await;
        let model = header_retry_model(provider_id, server.endpoint.clone(), 30);
        let app = app_with_privacy_policy(privacy_policy(provider_id)).await;
        let budget = controlled_budget(5);
        let flag = Arc::new(AtomicBool::new(false));
        let token = tokio_util::sync::CancellationToken::new();
        let mut collector = ReplayCollector::default();
        let stream = run_llm_stream(
            app,
            controlled_params(
                &model,
                Some(budget.clone()),
                Some((flag.clone(), token.clone())),
            ),
            &mut collector,
        );
        tokio::pin!(stream);
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::select! {
                _ = server.received.notified() => {},
                result = &mut stream => panic!("stream completed before request: {:?}", result.err()),
            }
        })
        .await
        .expect("request must reach the provider");
        flag.store(true, Ordering::SeqCst);
        token.cancel();
        let error = tokio::time::timeout(Duration::from_secs(10), &mut stream)
            .await
            .expect("stop must interrupt the send")
            .err()
            .expect("stopped request must fail");
        assert_eq!(error.message, ABORT_ERROR_MESSAGE);
        assert_eq!(server.hits.load(Ordering::SeqCst), 1);
        assert_eq!(budget.sends_used(), 1);
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn recovery_budget_exhausted_or_cancelled_sends_nothing() {
        let provider_id = "controlled-exhausted";
        let server = counting_server(Some("200 OK")).await;
        let model = header_retry_model(provider_id, server.endpoint.clone(), 1);
        let app = app_with_privacy_policy(privacy_policy(provider_id)).await;

        let exhausted = controlled_budget(0);
        exhausted.reserve_send().unwrap();
        let mut collector = ReplayCollector::default();
        let error = run_llm_stream(
            app.clone(),
            controlled_params(&model, Some(exhausted), None),
            &mut collector,
        )
        .await
        .err()
        .expect("exhausted budget must refuse");
        assert_eq!(error.message, "Recovery retries exhausted");

        let cancelled = controlled_budget(5);
        cancelled.cancel();
        let error = run_llm_stream(
            app,
            controlled_params(&model, Some(cancelled.clone()), None),
            &mut collector,
        )
        .await
        .err()
        .expect("cancelled budget must refuse");
        assert_eq!(error.message, "Recovery cancelled");
        assert_eq!(cancelled.sends_used(), 0);
        assert_eq!(server.hits.load(Ordering::SeqCst), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn recovery_controlled_credential_rejection_is_not_resent() {
        let provider_id = "controlled_helper";
        crate::providers::credential::invalidate(provider_id);
        let server = counting_server(Some("401 Unauthorized")).await;
        let dir = tempfile::tempdir().unwrap();
        let count = dir.path().join("token-count");
        let helper = format!(
            "n=$(cat '{}' 2>/dev/null || echo 0); n=$((n+1)); echo $n > '{}'; echo $n",
            count.display(),
            count.display()
        );
        let mut model = model_record(provider_id);
        model.endpoint = server.endpoint.clone();
        model.credential = Some(CredentialSpec::Command {
            command: "sh".to_string(),
            args: vec!["-c".to_string(), helper],
            timeout_ms: DEFAULT_CREDENTIAL_TIMEOUT_MS,
            refresh_interval_ms: DEFAULT_CREDENTIAL_REFRESH_INTERVAL_MS,
            cwd: None,
            env_passthrough: Vec::new(),
        });
        let app = app_with_privacy_policy(privacy_policy(provider_id)).await;
        let budget = controlled_budget(0);
        let mut collector = ReplayCollector::default();
        let error = run_llm_stream(
            app,
            controlled_params(&model, Some(budget.clone()), None),
            &mut collector,
        )
        .await
        .err()
        .expect("exhausted credential resend budget must fail");
        assert!(
            error.message.contains("Recovery retries exhausted"),
            "{error}"
        );
        assert_eq!(server.hits.load(Ordering::SeqCst), 1);
        assert_eq!(budget.sends_used(), 1);
        crate::providers::credential::invalidate(provider_id);
    }
}
