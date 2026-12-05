use super::handlers::instant_settings::{ProviderScope, SETTINGS_DISPATCH_REFUSED};
use super::perf_diagnostics;
use super::stream_core::{
    published_provider, CountHandoff, LlmStreamError, PublishedProvider, ABORT_ERROR_MESSAGE,
};
use super::types::ChatSession;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use futures::FutureExt;
use reqwest::header::{HeaderMap, ACCEPT, CONTENT_TYPE};
use serde_json::Value;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use crate::call_validation::ChatUsage;
use crate::caps::BaseModelRecord;
use crate::global_context::SharedGlobalContext;
use crate::llm::adapter::{AdapterSettings, HttpParts, LlmWireAdapter};
use crate::llm::LlmRequest;
use crate::privacy::filename_filter;
use crate::providers::{oauth_refresh::resolve_live_oauth_model, ProviderRegistry};
use refact_core::model_caps::{ANTHROPIC_CLOUD_TOKENIZER, CLAUDE_CLOUD_TOKENIZER_ALIAS};

const CLOUD_TOKEN_COUNT_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) fn take_ready_input_token_count(
    task: Option<tokio_util::task::AbortOnDropHandle<Option<CloudInputTokenCount>>>,
    stream_has_usage: bool,
) -> Option<CloudInputTokenCount> {
    let mut task = task?;
    if stream_has_usage {
        return None;
    }
    match tokio::task::unconstrained(&mut task).now_or_never()? {
        Ok(usage) => usage,
        Err(err) if !err.is_cancelled() => {
            warn!(error = %err, "cloud token count task failed");
            None
        }
        _ => None,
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

#[cfg(test)]
tokio::task_local! {
    pub(super) static INPUT_COUNT_LAUNCHES: std::cell::Cell<usize>;
    static COUNT_SCOPE_RESOLVED: Arc<dyn Fn() -> futures::future::BoxFuture<'static, ()> + Send + Sync>;
}

pub(super) fn spawn_input_token_count_task(
    gcx: SharedGlobalContext,
    client: reqwest::Client,
    req: &LlmRequest,
    model_rec: &BaseModelRecord,
    chat_id: Option<String>,
    admission: Option<ScopedCount>,
    governance: Option<super::stream_core::GovernedRequest>,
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
    let published = published_provider()
        .filter(|provider| provider.is_model(&model_rec.id))
        .or_else(|| PublishedProvider::from_model(&model_rec));
    #[cfg(test)]
    let _ = INPUT_COUNT_LAUNCHES.try_with(|launches| launches.set(launches.get() + 1));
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
                try_count_input_tokens(&gcx, &client, &req, &model_rec, scoped, &abort, published, governance)
                    .await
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
    req: &LlmRequest,
    settings: &AdapterSettings,
) -> Result<(HttpParts, usize), String> {
    if settings.api_key.is_empty() && settings.auth_token.is_empty() {
        return Err("Anthropic cloud token count requires an API key or auth token".to_string());
    }
    let count_url = anthropic_count_url(&settings.endpoint)
        .ok_or_else(|| "Anthropic cloud token count requires a /messages endpoint".to_string())?;

    let mut http = crate::llm::adapters::anthropic::AnthropicAdapter.build_http(req, settings)?;
    let output_token_reserve =
        body_usize(&http.body, "max_tokens").unwrap_or(req.params.max_tokens);
    http.url = count_url;
    strip_anthropic_count_unsupported_fields(&mut http.body);
    Ok((http, output_token_reserve))
}

fn cloud_count_http_parts(
    req: &LlmRequest,
    model_rec: &BaseModelRecord,
) -> Result<Option<(HttpParts, usize)>, String> {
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
        CloudTokenizerKind::Anthropic => anthropic_count_http_parts(req, &settings)?,
    };
    Ok(Some(parts))
}

fn response_input_tokens(body: &Value) -> Option<usize> {
    body.get("input_tokens")?.as_u64().map(|n| n as usize)
}

fn header_names(headers: &HeaderMap) -> Vec<String> {
    headers.keys().map(|key| key.as_str().to_string()).collect()
}

fn build_cloud_count_request(
    client: &reqwest::Client,
    http_parts: &HttpParts,
) -> Result<reqwest::Request, String> {
    let mut headers = http_parts.headers.clone();
    // The bearer the adapter wrote is as secret as one a send binds.
    if let Some(authorization) = headers.get_mut(reqwest::header::AUTHORIZATION) {
        authorization.set_sensitive(true);
    }
    let mut request = client
        .post(&http_parts.url)
        .headers(headers)
        .header(ACCEPT, "application/json")
        .json(&http_parts.body)
        .timeout(CLOUD_TOKEN_COUNT_TIMEOUT);
    if !http_parts.headers.contains_key(CONTENT_TYPE) {
        request = request.header(CONTENT_TYPE, "application/json");
    }
    request.build().map_err(|err| err.without_url().to_string())
}

async fn send_cloud_count_request(
    client: &reqwest::Client,
    http_parts: &HttpParts,
    gcx: &SharedGlobalContext,
    scope: Option<&ProviderScope>,
    governance: Option<&super::stream_core::GovernedRequest>,
    abort: &AtomicBool,
    check: impl FnOnce(Option<&mut ChatSession>, &ProviderRegistry) -> Result<(), LlmStreamError>,
) -> Result<usize, String> {
    let request = build_cloud_count_request(client, http_parts)?;
    check_count_handoff(gcx, scope, governance, check).await?;
    if abort.load(Ordering::Acquire) {
        return Err(ABORT_ERROR_MESSAGE.to_owned());
    }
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
    gcx: &SharedGlobalContext,
    scope: Option<&ProviderScope>,
    governance: Option<&super::stream_core::GovernedRequest>,
    check: impl FnOnce(Option<&mut ChatSession>, &ProviderRegistry) -> Result<(), LlmStreamError>,
) -> Result<(), LlmStreamError> {
    let refused = || SETTINGS_DISPATCH_REFUSED.to_owned();
    let owner = match (scope, governance) {
        (Some(scope), governance) => {
            if governance.is_some_and(|request| !request.owner.ptr_eq(&Arc::downgrade(&scope.session))) {
                return Err(refused().into());
            }
            scope.session.clone()
        }
        (None, Some(request)) => request.owner.upgrade().ok_or_else(refused)?,
        (None, None) => return check(None, &*gcx.providers.read().await),
    };
    let mut verified = None;
    let (mut live, registry) = loop {
        let live = owner.lock().await;
        if let Some(request) = governance {
            let binding = request.pin.verify_locked(&live)?;
            if verified.as_ref() != Some(&binding) {
                drop(live);
                request.pin.verify_rebound_scope(gcx, &binding)?;
                #[cfg(test)]
                if let Ok(hook) = COUNT_SCOPE_RESOLVED.try_with(Clone::clone) {
                    hook().await;
                }
                verified = Some(binding);
                continue;
            }
        }
        match gcx.providers.try_read() {
            Ok(registry) => break (live, registry),
            Err(_) => {
                drop(live);
                drop(gcx.providers.read().await);
            }
        }
    };
    let _registered_owner = gcx.chat_sessions.owner_guard(&live.chat_id)
        .filter(|registered| registered.is_owner(&owner))
        .ok_or_else(refused)?;
    let Some(scope) = scope else {
        return check(None, &registry);
    };
    if scope.execution_abort.load(Ordering::Acquire)
        || live.user_interrupt_flag.load(Ordering::Acquire)
        || !Arc::ptr_eq(&scope.execution_abort, &live.execution_abort)
    {
        return Err(ABORT_ERROR_MESSAGE.to_owned().into());
    }
    scope
        .pin
        .verify(&scope.app, &scope.session, &live)
        .map_err(|_| refused())?;
    {
        let settings = live.settings.lock().unwrap();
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
    check(Some(&mut live), &registry)
}

async fn try_count_input_tokens(
    gcx: &SharedGlobalContext,
    client: &reqwest::Client,
    req: &LlmRequest,
    model_rec: &BaseModelRecord,
    scoped: Option<(ProviderScope, CountHandoff)>,
    abort: &AtomicBool,
    published: Option<PublishedProvider>,
    governance: Option<super::stream_core::GovernedRequest>,
) -> Option<CloudInputTokenCount> {
    let provider = model_rec.id.split('/').next().unwrap_or_default();
    let revision = {
        let registry = gcx.providers.read().await;
        if let Some(published) = &published {
            if published.verify(&registry).is_err() {
                return None;
            }
        }
        registry.instance_revisions().get(provider).copied()
    };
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
    let (parts, output_token_reserve) = match cloud_count_http_parts(req, model_rec) {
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
    let check = |session: Option<&mut ChatSession>, providers: &ProviderRegistry| {
        if abort.load(Ordering::Acquire) {
            return Err(ABORT_ERROR_MESSAGE.to_owned().into());
        }
        if let Some(published) = &published {
            published.verify(providers)?;
        }
        if providers.instance_revisions().get(provider).copied() != revision
            || auth_epoch.is_some_and(|epoch| providers.auth_epoch(provider) != Some(epoch))
        {
            return Err("Cloud count provider changed".to_owned().into());
        }
        if let (Some(handoff), Some(session)) = (&handoff, session) {
            handoff.verify(session, providers)?;
        } else {
            filename_filter::check_messages(gcx, &req.messages, &model_rec.id)?;
        }
        Ok(())
    };
    match send_cloud_count_request(client, &parts, gcx, scope.as_ref(), governance.as_ref(), abort, check).await {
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

    #[tokio::test]
    async fn completed_cloud_count_is_used_only_without_stream_usage() {
        for stream_has_usage in [true, false] {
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
            let usage = take_ready_input_token_count(Some(task), stream_has_usage);
            if stream_has_usage {
                assert!(usage.is_none());
            } else {
                let usage = usage.expect("a completed count is available as fallback");
                assert_eq!(usage.usage.prompt_tokens, 42);
                assert_eq!(usage.output_token_reserve, 8);
            }
        }
    }

    #[test]
    fn the_count_request_sends_its_bearer_as_a_sensitive_header() {
        let mut headers = HeaderMap::new();
        headers.insert(
            reqwest::header::AUTHORIZATION,
            reqwest::header::HeaderValue::from_static("Bearer count-secret"),
        );
        let parts = HttpParts {
            url: "https://provider.invalid/v1/messages/count_tokens".into(),
            headers,
            body: serde_json::json!({}),
        };
        let request = build_cloud_count_request(&reqwest::Client::new(), &parts).unwrap();
        let authorization = &request.headers()[reqwest::header::AUTHORIZATION];
        assert_eq!(authorization, "Bearer count-secret");
        assert!(authorization.is_sensitive(), "the adapter's bearer went out as an ordinary header");
    }

    #[tokio::test]
    async fn pending_cloud_count_is_cancelled_without_waiting() {
        let (mut release, held) = tokio::sync::oneshot::channel::<()>();
        let task = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            held.await.unwrap();
            panic!("the pending count must be cancelled, not released")
        }));
        assert!(take_ready_input_token_count(Some(task), false).is_none());
        release.closed().await;
    }

    #[tokio::test]
    async fn count_admission_rechecks_legacy_and_prompt_custody_after_scope_resolution() {
        use crate::chat::generation::ProviderGovernance;
        use crate::chat::stream_core::GovernedRequest;
        use tokio::io::AsyncWriteExt;

        for changed in ["none", "provider", "head"] {
            let gcx = crate::global_context::tests::make_test_gcx().await;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let parts = HttpParts {
                url: format!("http://{}/count_tokens", listener.local_addr().unwrap()),
                headers: HeaderMap::new(),
                body: serde_json::json!({"messages": []}),
            };
            let mut live = ChatSession::new(format!("count-admission-{changed}"));
            live.messages.push(ChatMessage::new("system".into(), "original head".into()));
            let pin = ProviderGovernance::capture(&live).unwrap().resolve(&gcx);
            let id = live.chat_id.clone();
            let session = Arc::new(tokio::sync::Mutex::new(live));
            gcx.chat_sessions.write().await.insert(id, session.clone());
            let governance = GovernedRequest { pin, owner: Arc::downgrade(&session) };
            let live_provider = Arc::new(AtomicBool::new(true));
            let before_final_handoff = {
                let (live_provider, session) = (live_provider.clone(), session.clone());
                Arc::new(move || {
                    let (live_provider, session) = (live_provider.clone(), session.clone());
                    async move {
                        if changed == "provider" {
                            live_provider.store(false, Ordering::Release);
                        } else if changed == "head" {
                            session.lock().await.messages[0].content = crate::call_validation::ChatContent::SimpleText("changed head".into());
                        }
                    }.boxed()
                })
            };
            let server = tokio::spawn(async move {
                if let Ok(Ok((mut socket, _))) = tokio::time::timeout(Duration::from_millis(250), listener.accept()).await {
                    use tokio::io::AsyncReadExt;
                    let mut end = Vec::new();
                    while !end.ends_with(b"\r\n\r\n") {
                        end.push(socket.read_u8().await.unwrap());
                    }
                    assert!(end.starts_with(b"POST /count_tokens HTTP/1.1\r\n"));
                    socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 18\r\nConnection: close\r\n\r\n{\"input_tokens\":5}").await.unwrap();
                    true
                } else {
                    false
                }
            });
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let abort = AtomicBool::new(false);
            let result = COUNT_SCOPE_RESOLVED.scope(before_final_handoff, send_cloud_count_request(
                &client, &parts, &gcx, None, Some(&governance), &abort,
                |_, _| if live_provider.load(Ordering::Acquire) { Ok(()) } else { Err("revoked provider custody".to_owned().into()) },
            )).await;
            match changed {
                "none" => assert_eq!(result.unwrap(), 5),
                "provider" => assert_eq!(result.unwrap_err(), "revoked provider custody"),
                _ => assert!(result.unwrap_err().contains("instructions were missing")),
            }
            assert_eq!(server.await.unwrap(), changed == "none", "{changed}");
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
            let mut live = registry.get_mut("claude_code").unwrap();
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

    #[test]
    fn native_search_count_body_matches_stream_permission() {
        let mut model = base_model(
            ANTHROPIC_CLOUD_TOKENIZER,
            WireFormat::AnthropicMessages,
            "https://api.anthropic.com/v1/messages",
        );
        model.supports_web_search = true;
        for enabled in [false, true] {
            let mut request = req();
            request.native_web_search_enabled = enabled;
            let (count, _) = cloud_count_http_parts(&request, &model).unwrap().unwrap();
            let mut settings = test_settings(&model);
            settings.native_web_search_enabled = request.native_web_search_enabled;
            let stream = crate::llm::adapters::anthropic::AnthropicAdapter
                .build_http(&request, &settings)
                .unwrap();
            assert_eq!(count.body.get("tools"), stream.body.get("tools"));
            assert_eq!(count.body.get("tools").is_some(), enabled);
        }
    }

    #[test]
    fn native_claude_count_never_derives_anthropic_endpoint() {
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
            let error = cloud_count_http_parts(&req(), &model).err().unwrap();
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
