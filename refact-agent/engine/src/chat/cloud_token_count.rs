use super::handlers::instant_settings::{ProviderScope, SETTINGS_DISPATCH_REFUSED};
use super::perf_diagnostics;
use super::stream_core::{CountHandoff, LlmStreamError, ABORT_ERROR_MESSAGE};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use reqwest::header::{HeaderMap, ACCEPT, CONTENT_TYPE};
use serde_json::Value;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use crate::call_validation::ChatUsage;
use crate::caps::BaseModelRecord;
use crate::global_context::SharedGlobalContext;
use crate::llm::adapter::{AdapterSettings, HttpParts, LlmWireAdapter};
use crate::llm::LlmRequest;
use crate::privacy::{classification_cache::ClearanceStamp, destinations::clear_for_model_at_handoff};
use crate::providers::oauth_refresh::resolve_live_oauth_model;
use refact_core::model_caps::{ANTHROPIC_CLOUD_TOKENIZER, CLAUDE_CLOUD_TOKENIZER_ALIAS};

const CLOUD_TOKEN_COUNT_TIMEOUT: Duration = Duration::from_secs(10);
const CLOUD_TOKEN_COUNT_FALLBACK_WAIT: Duration = Duration::from_millis(200);

pub(crate) async fn finish_input_token_count(
    task: Option<tokio_util::task::AbortOnDropHandle<Option<CloudInputTokenCount>>>,
    stream_has_usage: bool,
    abort_token: tokio_util::sync::CancellationToken,
) -> Option<CloudInputTokenCount> {
    let mut task = task?;
    if stream_has_usage {
        return None;
    }
    tokio::select! {
        biased;
        result = tokio::task::unconstrained(&mut task) => match result {
            Ok(usage) => usage,
            Err(err) if !err.is_cancelled() => {
                warn!(error = %err, "cloud token count task failed");
                None
            }
            _ => None,
        },
        _ = super::stream_core::wait_for_abort_signal(Some(abort_token)) => None,
        _ = tokio::time::sleep(CLOUD_TOKEN_COUNT_FALLBACK_WAIT) => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloudTokenizerKind {
    Anthropic,
}

#[derive(Debug, Clone)]
pub struct CloudInputTokenCount {
    pub usage: ChatUsage,
    pub output_token_reserve: usize,
}

pub(super) struct ScopedCount {
    pub(super) scope: ProviderScope,
    pub(super) wake: tokio::sync::oneshot::Receiver<()>,
    pub(super) handoff: CountHandoff,
}

pub(super) fn spawn_input_token_count_task(
    gcx: SharedGlobalContext,
    client: reqwest::Client,
    req: &LlmRequest,
    model_rec: &BaseModelRecord,
    chat_id: Option<String>,
    admission: Option<ScopedCount>,
    abort: Arc<AtomicBool>,
) -> Option<JoinHandle<Option<CloudInputTokenCount>>> {
    let cloud_tokenizer_kind = cloud_tokenizer_kind(&model_rec.tokenizer)?;
    if admission.is_some()
        && model_rec.credential.is_some()
        && model_rec.tokenizer_api_key.is_empty()
    {
        return None;
    }
    let started_at = perf_diagnostics::is_enabled().then(std::time::Instant::now);
    let req = req.clone();
    let model_rec = model_rec.clone();
    Some(tokio::spawn(async move {
        let scoped = if let Some(admission) = admission {
            admission.wake.await.ok()?;
            Some((admission.scope, admission.handoff))
        } else {
            None
        };
        if abort.load(Ordering::Acquire) {
            return None;
        }
        let result = match cloud_tokenizer_kind {
            CloudTokenizerKind::Anthropic => {
                try_count_input_tokens(&gcx, &client, &req, &model_rec, scoped, &abort).await
            }
        };
        if let Some(started_at) = started_at {
            perf_diagnostics::record(
                perf_diagnostics::PerfComponent::StreamTokenCountRequest,
                chat_id.as_deref(),
                perf_diagnostics::PerfOutcome::Success,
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
        result
    }))
}

fn cloud_tokenizer_kind(tokenizer: &str) -> Option<CloudTokenizerKind> {
    match tokenizer.trim().to_ascii_lowercase().as_str() {
        ANTHROPIC_CLOUD_TOKENIZER | CLAUDE_CLOUD_TOKENIZER_ALIAS => {
            Some(CloudTokenizerKind::Anthropic)
        }
        _ => None,
    }
}

fn set_path_segments(url: &str, segments: &[&str]) -> Option<String> {
    let mut parsed = url::Url::parse(url).ok()?;
    {
        let mut path_segments = parsed.path_segments_mut().ok()?;
        path_segments.clear();
        path_segments.extend(segments.iter().copied());
    }
    Some(parsed.to_string())
}

fn path_segments(url: &str) -> Option<Vec<String>> {
    Some(
        url::Url::parse(url)
            .ok()?
            .path_segments()?
            .filter(|segment| !segment.is_empty())
            .map(str::to_string)
            .collect(),
    )
}

fn anthropic_count_url(endpoint: &str) -> Option<String> {
    let mut segments = path_segments(endpoint)?;
    if segments.last().map(String::as_str) == Some("count_tokens") {
        return set_path_segments(
            endpoint,
            &segments.iter().map(String::as_str).collect::<Vec<_>>(),
        );
    }
    if segments.last().map(String::as_str) == Some("messages") {
        segments.push("count_tokens".to_string());
        return set_path_segments(
            endpoint,
            &segments.iter().map(String::as_str).collect::<Vec<_>>(),
        );
    }
    None
}

fn strip_anthropic_count_unsupported_fields(body: &mut Value) {
    if let Some(obj) = body.as_object_mut() {
        for key in [
            "max_tokens",
            "temperature",
            "stop_sequences",
            "stream",
            "metadata",
            "service_tier",
            "container",
            "context_management",
            "mcp_servers",
        ] {
            obj.remove(key);
        }
    }
}

fn body_usize(body: &Value, key: &str) -> Option<usize> {
    body.get(key)?.as_u64().map(|value| value as usize)
}

fn anthropic_count_http_parts(
    gcx: &SharedGlobalContext,
    req: &LlmRequest,
    model_rec: &BaseModelRecord,
    settings: &AdapterSettings,
) -> Result<(HttpParts, usize, ClearanceStamp), String> {
    if settings.api_key.is_empty() && settings.auth_token.is_empty() {
        return Err("Anthropic cloud token count requires an API key or auth token".to_string());
    }
    let count_url = anthropic_count_url(&settings.endpoint)
        .ok_or_else(|| "Anthropic cloud token count requires a /messages endpoint".to_string())?;

    let (cleared_req, privacy) = clear_for_model_at_handoff(gcx, req.clone(), model_rec)?;
    let mut http =
        crate::llm::adapters::anthropic::AnthropicAdapter.build_http(&cleared_req, settings)?;
    let output_token_reserve =
        body_usize(&http.body, "max_tokens").unwrap_or(req.params.max_tokens);
    http.url = count_url;
    strip_anthropic_count_unsupported_fields(&mut http.body);
    Ok((http, output_token_reserve, privacy))
}

fn cloud_count_http_parts(
    gcx: &SharedGlobalContext,
    req: &LlmRequest,
    model_rec: &BaseModelRecord,
) -> Result<Option<(HttpParts, usize, ClearanceStamp)>, String> {
    if model_rec
        .extra_headers
        .contains_key(refact_core::claude_backend::CLAUDE_TRANSPORT_HEADER)
    {
        return Err("Cloud token counting is unsupported for the selected Claude backend; using local estimation".to_string());
    }
    let Some(kind) = cloud_tokenizer_kind(&model_rec.tokenizer) else {
        return Ok(None);
    };

    let api_key = if model_rec.tokenizer_api_key.is_empty() {
        model_rec.api_key.clone()
    } else {
        model_rec.tokenizer_api_key.clone()
    };

    let settings = AdapterSettings {
        api_key,
        auth_token: model_rec.auth_token.clone(),
        endpoint: model_rec.endpoint.clone(),
        extra_headers: model_rec.extra_headers.clone(),
        model_name: model_rec.name.clone(),
        supports_tools: true,
        supports_reasoning: true,
        reasoning_type: None,
        supports_temperature: true,
        supports_max_completion_tokens: model_rec.supports_max_completion_tokens,
        eof_is_done: model_rec.eof_is_done,
        native_web_search_enabled: req.native_web_search_enabled,
        supports_cache_control: model_rec.supports_cache_control,
    };

    let parts = match kind {
        CloudTokenizerKind::Anthropic => {
            anthropic_count_http_parts(gcx, req, model_rec, &settings)?
        }
    };
    Ok(Some(parts))
}

fn response_input_tokens(body: &Value) -> Option<usize> {
    body.get("input_tokens")?.as_u64().map(|n| n as usize)
}

fn header_names(headers: &HeaderMap) -> Vec<String> {
    headers.keys().map(|key| key.as_str().to_string()).collect()
}

async fn send_cloud_count_request(
    client: &reqwest::Client,
    http_parts: &HttpParts,
    scope: Option<&ProviderScope>,
    check: impl FnOnce() -> Result<(), LlmStreamError>,
) -> Result<usize, String> {
    let mut request = client
        .post(&http_parts.url)
        .headers(http_parts.headers.clone())
        .header(ACCEPT, "application/json")
        .json(&http_parts.body)
        .timeout(CLOUD_TOKEN_COUNT_TIMEOUT);

    if !http_parts.headers.contains_key(CONTENT_TYPE) {
        request = request.header(CONTENT_TYPE, "application/json");
    }
    let request = request
        .build()
        .map_err(|err| err.without_url().to_string())?;
    check_count_handoff(scope, check).await?;
    let response = client
        .execute(request)
        .await
        .map_err(|err| format!("cloud token count request failed: {err}"))?;
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|err| format!("cloud token count response read failed: {err}"))?;
    if !status.is_success() {
        return Err(format!(
            "cloud token count failed with status {status}: {}",
            text.chars().take(300).collect::<String>()
        ));
    }
    let body: Value = serde_json::from_str(&text)
        .map_err(|err| format!("cloud token count response was not JSON: {err}"))?;
    response_input_tokens(&body)
        .ok_or_else(|| format!("cloud token count response missing input_tokens: {body}"))
}

async fn check_count_handoff(
    scope: Option<&ProviderScope>,
    check: impl FnOnce() -> Result<(), LlmStreamError>,
) -> Result<(), LlmStreamError> {
    let Some(scope) = scope else {
        return check();
    };
    let live = scope.session.lock().await;
    if scope.execution_abort.load(Ordering::Acquire)
        || live.user_interrupt_flag.load(Ordering::Acquire)
        || !Arc::ptr_eq(&scope.execution_abort, &live.execution_abort)
    {
        return Err(ABORT_ERROR_MESSAGE.to_owned().into());
    }
    let refused = || SETTINGS_DISPATCH_REFUSED.to_owned();
    scope
        .pin
        .verify(&scope.app, &scope.session, &live)
        .map_err(|_| refused())?;
    {
        let settings = live.settings.try_lock().map_err(|_| refused())?;
        if !scope.admitted.load(Ordering::Acquire)
            || !settings.dispatched
            || settings.awaiting_dispatch.as_ref().is_none_or(|pin| {
                pin.request_id != scope.pin.request_id
                    || !Arc::ptr_eq(&pin.compression_cap, &scope.pin.compression_cap)
            })
            || settings.awaiting_message_id.as_ref().is_some_and(|id| {
                live.messages
                    .iter()
                    .rev()
                    .find(|msg| msg.role == "user")
                    .is_none_or(|msg| &msg.message_id != id)
            })
        {
            return Err(refused().into());
        }
    }
    check()
}

async fn try_count_input_tokens(
    gcx: &SharedGlobalContext,
    client: &reqwest::Client,
    req: &LlmRequest,
    model_rec: &BaseModelRecord,
    scoped: Option<(ProviderScope, CountHandoff)>,
    abort: &AtomicBool,
) -> Option<CloudInputTokenCount> {
    let provider = model_rec.id.split('/').next().unwrap_or_default();
    let revision = gcx
        .providers
        .read()
        .await
        .instance_revisions()
        .get(provider)
        .copied();
    let (scope, handoff) = match scoped {
        Some((scope, handoff)) => (Some(scope), Some(handoff)),
        None => (None, None),
    };
    let live_model = match resolve_live_oauth_model(gcx, model_rec).await {
        Ok(model) => model,
        Err(err) => {
            debug!(model = %model_rec.id, error = %err, "cloud token count not available");
            return None;
        }
    };
    let model_rec = live_model.as_ref().unwrap_or(model_rec);
    let (parts, output_token_reserve, privacy) = match cloud_count_http_parts(gcx, req, model_rec) {
        Ok(Some(parts)) => parts,
        Ok(None) => return None,
        Err(err) => {
            debug!(model = %model_rec.id, error = %err, "cloud token count not available");
            return None;
        }
    };

    debug!(
        model = %model_rec.id,
        url = %parts.url,
        headers = ?header_names(&parts.headers),
        "cloud token count request"
    );

    let auth_epoch = crate::providers::oauth_refresh::model_oauth_auth_epoch(model_rec);
    let check = || {
        if abort.load(Ordering::Acquire) {
            return Err(ABORT_ERROR_MESSAGE.to_owned().into());
        }
        let providers = gcx
            .providers
            .try_read()
            .map_err(|_| "Cloud count provider changed".to_owned())?;
        if providers.instance_revisions().get(provider).copied() != revision
            || auth_epoch.is_some_and(|epoch| providers.auth_epoch(provider) != Some(epoch))
        {
            return Err("Cloud count provider changed".to_owned().into());
        }
        let _privacy = privacy
            .try_commit_scope(gcx)
            .ok_or_else(|| refact_privacy::gate::PRIVACY_CONTEXT_CHANGED.to_owned())?;
        drop(providers);
        drop(_privacy);
        if let Some(handoff) = &handoff {
            handoff.verify()?;
        }
        Ok(())
    };
    match send_cloud_count_request(client, &parts, scope.as_ref(), check).await {
        Ok(input_tokens) => Some(CloudInputTokenCount {
            usage: ChatUsage {
                prompt_tokens: input_tokens,
                completion_tokens: 0,
                total_tokens: input_tokens,
                cache_creation_tokens: None,
                cache_read_tokens: None,
                metering_usd: None,
            },
            output_token_reserve,
        }),
        Err(err) => {
            warn!(model = %model_rec.id, error = %err, "cloud token count failed; falling back to local estimate/provider usage");
            None
        }
    }
}

pub fn cloud_input_exceeds_context(
    usage: &ChatUsage,
    context_limit: usize,
    output_token_reserve: usize,
) -> bool {
    context_limit > 0 && usage.prompt_tokens.saturating_add(output_token_reserve) > context_limit
}

pub fn cloud_context_limit_message(
    usage: &ChatUsage,
    model_rec: &BaseModelRecord,
    context_limit: usize,
    output_token_reserve: usize,
) -> String {
    format!(
        "Cloud token count for model '{}' is {} input tokens plus {} reserved output tokens, exceeding the configured context window of {} tokens",
        model_rec.id, usage.prompt_tokens, output_token_reserve, context_limit
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call_validation::ChatMessage;
    use crate::llm::WireFormat;
    use refact_privacy::PrivacyPolicy;

    #[tokio::test(start_paused = true)]
    async fn ready_cloud_count_is_preserved_on_stop() {

        let task = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async {
            Some(CloudInputTokenCount {
                usage: ChatUsage {
                    prompt_tokens: 42,
                    total_tokens: 42,
                    ..Default::default()
                },
                output_token_reserve: 8,
            })
        }));
        while !task.is_finished() {
            tokio::task::yield_now().await;
        }
        let started = tokio::time::Instant::now();
        let cancellation = tokio_util::sync::CancellationToken::new();
        cancellation.cancel();
        let usage = finish_input_token_count(Some(task), false, cancellation)
        .await
        .expect("Stop must preserve a completed count");
        assert_eq!(usage.usage.prompt_tokens, 42);
        assert_eq!(usage.output_token_reserve, 8);
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn slow_cloud_count_does_not_delay_stream_usage_or_stop() {
        for (stream_usage, stopped, expected_ms) in
            [(true, false, 0), (false, true, 0), (false, false, 200)]
        {
            let task = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async {
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                None
            }));
            let started = tokio::time::Instant::now();
            let cancellation = tokio_util::sync::CancellationToken::new();
            if stopped {
                cancellation.cancel();
            }
            assert!(super::finish_input_token_count(Some(task), stream_usage, cancellation)
            .await
            .is_none());
            assert_eq!(
                started.elapsed(),
                std::time::Duration::from_millis(expected_ms)
            );
        }
    }

    #[tokio::test]
    async fn admitted_count_sends_the_current_oauth_token() {
        use crate::providers::claude_code::{ClaudeCodeProvider, CLAUDE_CODE_OAUTH_EXPIRES_AT_HEADER};
        use crate::providers::oauth_refresh::OAUTH_AUTH_EPOCH_HEADER;
        use axum::http::{header::AUTHORIZATION, StatusCode};
        use axum::{routing::post, Json, Router};

        let gcx = crate::global_context::tests::make_test_gcx().await;
        let mut provider = ClaudeCodeProvider::default();
        provider.oauth_tokens.access_token = "old-test-token".into();
        provider.oauth_tokens.expires_at = i64::MAX;
        let epoch = {
            let mut registry = gcx.providers.write().await;
            registry.add(Box::new(provider));
            registry.auth_epoch("claude_code").unwrap()
        };

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut model = base_model(
            ANTHROPIC_CLOUD_TOKENIZER,
            WireFormat::AnthropicMessages,
            &format!("http://{}/v1/messages", listener.local_addr().unwrap()),
        );
        model.id = "claude_code/test".into();
        model.auth_token = "old-test-token".into();
        model
            .extra_headers
            .insert(OAUTH_AUTH_EPOCH_HEADER.into(), epoch.to_string());
        model.extra_headers.insert(
            CLAUDE_CODE_OAUTH_EXPIRES_AT_HEADER.into(),
            i64::MAX.to_string(),
        );
        let mut request = req();
        request.model_id = model.id.clone();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        {
            let mut registry = gcx.providers.write().await;
            let live = registry.get_mut("claude_code").unwrap();
            live.as_any_mut()
                .downcast_mut::<ClaudeCodeProvider>()
                .unwrap()
                .oauth_tokens
                .access_token = "current-test-token".into();
        }
        let task = spawn_input_token_count_task(
            gcx.clone(),
            client,
            &request,
            &model,
            None,
            None,
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();

        let server = Router::new().route(
            "/v1/messages/count_tokens",
            post(|headers: axum::http::HeaderMap| async move {
                let status = if headers.get(AUTHORIZATION).and_then(|h| h.to_str().ok())
                    == Some("Bearer current-test-token")
                {
                    StatusCode::OK
                } else {
                    StatusCode::UNAUTHORIZED
                };
                (status, Json(serde_json::json!({"input_tokens": 42})))
            }),
        );
        let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
            axum::Server::from_tcp(listener)
                .unwrap()
                .serve(server.into_make_service()),
        ));
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            tokio_util::task::AbortOnDropHandle::new(task),
        )
        .await
        .expect("count request did not reach the loopback stub");
        assert_eq!(
            result
                .unwrap()
                .expect("count did not use current OAuth")
                .usage
                .prompt_tokens,
            42
        );
    }

    fn req() -> LlmRequest {
        LlmRequest::new(
            "openai/gpt-4.1".to_string(),
            vec![ChatMessage::new("user".to_string(), "hello".to_string())],
        )
    }

    #[tokio::test]
    async fn native_search_count_body_matches_stream_permission() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let mut model = base_model(
            ANTHROPIC_CLOUD_TOKENIZER,
            WireFormat::AnthropicMessages,
            "https://api.anthropic.com/v1/messages",
        );
        model.supports_web_search = true;
        for enabled in [false, true] {
            let mut request = req();
            request.native_web_search_enabled = enabled;
            let (count, _, _) = cloud_count_http_parts(&gcx, &request, &model)
                .unwrap()
                .unwrap();
            let mut settings = test_settings(&model);
            settings.native_web_search_enabled = request.native_web_search_enabled;
            let stream = crate::llm::adapters::anthropic::AnthropicAdapter
                .build_http(&cleared(request.clone(), &model), &settings)
                .unwrap();
            assert_eq!(count.body.get("tools"), stream.body.get("tools"));
            assert_eq!(count.body.get("tools").is_some(), enabled);
        }
    }

    #[tokio::test]
    async fn native_claude_count_never_derives_anthropic_endpoint() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        for backend in ["bedrock", "vertex", "custom", "foundry", "anthropic"] {
            let mut model = base_model(
                ANTHROPIC_CLOUD_TOKENIZER,
                WireFormat::AnthropicMessages,
                "https://api.anthropic.com/v1/messages",
            );
            model.auth_token = "stale-subscription-token".into();
            model.extra_headers.insert(
                refact_core::claude_backend::CLAUDE_TRANSPORT_HEADER.into(),
                format!("{{\"backend\":\"{backend}\"}}"),
            );
            let error = cloud_count_http_parts(&gcx, &req(), &model).err().unwrap();
            assert!(error.contains("unsupported for the selected Claude backend"));
        }
    }

    fn base_model(tokenizer: &str, wire_format: WireFormat, endpoint: &str) -> BaseModelRecord {
        BaseModelRecord {
            id: "openai/gpt-4.1".to_string(),
            name: "gpt-4.1".to_string(),
            tokenizer: tokenizer.to_string(),
            wire_format,
            endpoint: endpoint.to_string(),
            api_key: "sk-test".to_string(),
            supports_cache_control: true,
            ..Default::default()
        }
    }

    fn test_settings(model: &BaseModelRecord) -> AdapterSettings {
        AdapterSettings {
            api_key: model.api_key.clone(),
            auth_token: model.auth_token.clone(),
            endpoint: model.endpoint.clone(),
            extra_headers: model.extra_headers.clone(),
            model_name: model.name.clone(),
            supports_tools: true,
            supports_reasoning: true,
            reasoning_type: None,
            supports_temperature: true,
            supports_max_completion_tokens: model.supports_max_completion_tokens,
            eof_is_done: model.eof_is_done,
            native_web_search_enabled: false,
            supports_cache_control: model.supports_cache_control,
        }
    }

    fn cleared(
        request: LlmRequest,
        model: &BaseModelRecord,
    ) -> refact_privacy::Cleared<LlmRequest> {
        let policy = PrivacyPolicy {
            blocked: Vec::new(),
            zones: vec![refact_privacy::Zone {
                name: "normal".to_string(),
                patterns: vec!["*".to_string()],
                send_to: vec!["*".to_string()],
                on_shell_read: refact_privacy::ShellBehavior::Withhold,
            }],
            subagents: refact_privacy::SubagentPolicy::default(),
            ..Default::default()
        };
        let compiled = policy.compile().unwrap();
        refact_privacy::clear(
            request,
            &refact_privacy::Destination {
                id: refact_privacy::DestinationId("openai".to_string()),
                kind: refact_privacy::DestinationKind::Provider,
                display_name: model.id.clone(),
            },
            &compiled,
        )
        .unwrap()
    }

    #[test]
    fn cloud_context_limit_reserves_requested_output_tokens() {
        let usage = ChatUsage {
            prompt_tokens: 90,
            total_tokens: 90,
            ..Default::default()
        };

        assert!(!cloud_input_exceeds_context(&usage, 100, 10));
        assert!(cloud_input_exceeds_context(&usage, 100, 11));
    }
}
