use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::task::JoinHandle;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures::StreamExt;
use refact_runtime_api::event_bus::metadata_payloads::{
    ProviderItems, ProviderOAuthItem, ProviderReadinessItem, QuotaUnavailableReason,
};
use refact_runtime_api::event_bus::payload::{QuotaRefreshAck, QuotaRefreshRequest};
use refact_runtime_api::event_bus::Topic;
use serde::Serialize;
use tokio::sync::Notify;

use super::{hub::Partition, project_key};
use crate::app_state::AppState;
use crate::global_context::GlobalContext;
use crate::http::routers::v1::work;
use crate::providers::http::{
    oauth_supported_for_base, provider_list_from_registry, provider_quota_cached, ProviderListItem,
};
use crate::providers::quota::{ProviderQuotaCache, QuotaObservation};
use crate::providers::ProviderRegistry;

const MAX_QUOTA_ROWS: usize = 100;

#[derive(Default)]
pub(crate) struct RefreshQueue {
    requests: parking_lot::Mutex<RefreshState>,
    ready: Notify,
}

#[derive(Clone, Default)]
struct RefreshRequests {
    all: bool,
    named: BTreeSet<String>,
}

#[derive(Default)]
struct RefreshState {
    pending: RefreshRequests,
    active: RefreshRequests,
}

impl RefreshQueue {
    fn enqueue(&self, name: Option<String>, explicit: bool) {
        let mut state = self.requests.lock();
        if explicit
            && (state.active.all
                || name
                    .as_ref()
                    .is_some_and(|name| state.active.named.contains(name)))
        {
            return;
        }
        let requests = &mut state.pending;
        match name {
            Some(name) if !requests.all => {
                requests.named.insert(name);
                if requests.named.len() > MAX_QUOTA_ROWS {
                    requests.all = true;
                    requests.named.clear();
                }
            }
            None => {
                requests.all = true;
                requests.named.clear();
            }
            _ => {}
        }
        self.ready.notify_one();
    }

    fn begin(&self) -> RefreshRequests {
        let mut state = self.requests.lock();
        let wanted = std::mem::take(&mut state.pending);
        state.active.clone_from(&wanted);
        wanted
    }

    fn finish(&self) {
        self.requests.lock().active = RefreshRequests::default();
    }
}

pub(crate) async fn handle_v1_provider_quotas_refresh(
    State(app): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<QuotaRefreshRequest>,
) -> Response {
    if let Err(error) = work::authorize(&app, &headers) {
        return error.into_response();
    }
    if let Some(name) = &request.provider_name {
        if refact_providers::identity::validate_provider_instance_id(name).is_err() {
            return (StatusCode::BAD_REQUEST, "invalid provider name").into_response();
        }
        if !app
            .gcx
            .providers
            .read()
            .await
            .get(name)
            .is_some_and(|provider| !provider.is_hidden_from_list())
        {
            return (StatusCode::NOT_FOUND, "provider not found").into_response();
        }
    }
    app.gcx
        .client_state_refresh
        .quota_refresh
        .enqueue(request.provider_name, true);
    (
        StatusCode::ACCEPTED,
        Json(QuotaRefreshAck {
            accepted: true,
        }),
    )
        .into_response()
}

fn quota_supported(provider: &dyn crate::providers::traits::ProviderTrait) -> bool {
    let base = provider.base_provider_name();
    match base {
        "zhipu" => {
            return provider
                .as_any()
                .downcast_ref::<crate::providers::zhipu::ZhipuProvider>()
                .is_some_and(|p| p.quota_endpoint().is_some())
        }
        "opencode" => {
            return provider
                .as_any()
                .downcast_ref::<crate::providers::opencode::OpenCodeProvider>()
                .is_some_and(|p| p.effective_usage_endpoint().is_some())
        }
        "claude_code" => {
            return provider
                .as_any()
                .downcast_ref::<crate::providers::claude_code::ClaudeCodeProvider>()
                .is_some_and(|p| p.is_subscription())
        }
        _ => {}
    }
    matches!(
        base,
        "openai_codex" | "openrouter" | "google_antigravity" | "xai_oauth" | "litellm"
    )
}

fn publish(gcx: &GlobalContext, topic: Topic, payload: &impl Serialize, reset: bool) {
    let key = project_key(gcx, topic);
    let result = if reset {
        gcx.event_bus
            .reset(Partition::Project, key.clone(), payload)
    } else {
        gcx.event_bus
            .replace(Partition::Project, key.clone(), payload)
    };
    if result.is_err() {
        gcx.event_bus.invalidate(
            Partition::Project,
            key,
            refact_runtime_api::event_bus::GapReason::SourceLag,
        );
        tracing::warn!(
            topic = topic.name(),
            "provider projection could not be published"
        );
    }
}

pub(crate) fn publish_quota(
    gcx: &GlobalContext,
    registry: &ProviderRegistry,
    cache: &ProviderQuotaCache,
    reset: bool,
) {
    let sorted = registry
        .iter()
        .filter(|(_, provider)| !provider.is_hidden_from_list())
        .collect::<std::collections::BTreeMap<_, _>>();
    let quotas: Vec<_> = sorted
        .iter()
        .take(MAX_QUOTA_ROWS)
        .map(|(&name, provider)| {
            let base = provider.base_provider_name();
            if !quota_supported(*provider) {
                return QuotaObservation::pending(name, base, QuotaUnavailableReason::Unsupported);
            }
            cache
                .observations()
                .get(name)
                .filter(|(revision, _)| {
                    revision.as_ref() == registry.instance_revisions().get(name)
                })
                .map(|(_, value)| value.clone())
                .unwrap_or_else(|| {
                    QuotaObservation::pending(name, base, QuotaUnavailableReason::NotObserved)
                })
        })
        .collect();
    let revision = |name: &str| registry.instance_revisions().get(name).copied();
    let account = ProviderItems {
        providers: quotas
            .iter()
            .filter(|quota| matches!(quota.base_provider.as_str(), "openrouter" | "litellm"))
            .map(|quota| AccountObservation {
                provider_name: &quota.provider_name,
                base_provider: &quota.base_provider,
                available: quota.available,
                observed_at: quota.observed_at.as_deref(),
                stale_after: quota.stale_after.as_deref(),
                facts: &quota.facts,
                windows: &quota.windows,
                source: &quota.source,
                stale: quota.stale,
                revision: revision(&quota.provider_name),
                reason: quota.reason,
            })
            .collect(),
    };
    publish(gcx, Topic::ProviderAccount, &account, reset);
    publish(
        gcx,
        Topic::ProviderQuota,
        &QuotaRows {
            quotas: quotas
                .iter()
                .map(|quota| QuotaRow {
                    quota,
                    revision: revision(&quota.provider_name),
                })
                .collect(),
            truncated: sorted.len() > MAX_QUOTA_ROWS,
        },
        reset,
    );
}

#[derive(Serialize)]
struct QuotaRows<'a> {
    quotas: Vec<QuotaRow<'a>>,
    truncated: bool,
}

#[derive(Serialize)]
struct QuotaRow<'a> {
    #[serde(flatten)]
    quota: &'a QuotaObservation,
    revision: Option<u64>,
}

#[derive(Serialize)]
struct AccountObservation<'a> {
    provider_name: &'a str,
    base_provider: &'a str,
    available: bool,
    observed_at: Option<&'a str>,
    stale_after: Option<&'a str>,
    facts: &'a [crate::providers::quota::ProviderQuotaFact],
    windows: &'a [crate::providers::quota::ProviderQuotaWindow],
    source: &'a crate::providers::quota::ProviderQuotaSource,
    stale: bool,
    revision: Option<u64>,
    reason: Option<QuotaUnavailableReason>,
}

#[derive(Serialize)]
struct CatalogRow<'a> {
    #[serde(flatten)]
    provider: &'a ProviderListItem,
    revision: Option<u64>,
}

fn publish_catalog(gcx: &GlobalContext, registry: &ProviderRegistry) {
    let providers = provider_list_from_registry(registry);
    let readiness = providers
        .iter()
        .map(|item| ProviderReadinessItem {
            name: item.name.clone(),
            base_provider: item.base_provider.clone(),
            enabled: item.enabled,
            has_credentials: item.has_credentials,
            status: item.status,
        })
        .collect();
    let oauth = providers
        .iter()
        .filter(|item| oauth_supported_for_base(&item.base_provider))
        .map(|item| ProviderOAuthItem {
            name: item.name.clone(),
            base_provider: item.base_provider.clone(),
            configured: registry.get(&item.name).is_some_and(oauth_configured),
        })
        .collect();
    publish(
        gcx,
        Topic::ProviderCatalog,
        &ProviderItems {
            providers: providers
                .iter()
                .map(|provider| CatalogRow {
                    provider,
                    revision: registry.instance_revisions().get(&provider.name).copied(),
                })
                .collect(),
        },
        false,
    );
    publish(
        gcx,
        Topic::ProviderReadiness,
        &ProviderItems {
            providers: readiness,
        },
        false,
    );
    publish(
        gcx,
        Topic::ProviderOauth,
        &ProviderItems {
            providers: oauth,
        },
        false,
    );
}

fn oauth_configured(provider: &dyn crate::providers::traits::ProviderTrait) -> bool {
    use crate::providers::{
        claude_code::ClaudeCodeProvider, github_copilot::GitHubCopilotProvider,
        google_antigravity::GoogleAntigravityProvider, openai_codex::OpenAICodexProvider,
        xai_oauth::XAIOAuthProvider,
    };

    let provider = provider.as_any();
    if let Some(provider) = provider.downcast_ref::<ClaudeCodeProvider>() {
        provider.supports_oauth() && !provider.active_oauth_tokens().is_empty()
    } else if let Some(provider) = provider.downcast_ref::<OpenAICodexProvider>() {
        !provider.oauth_tokens.is_empty()
    } else if let Some(provider) = provider.downcast_ref::<GoogleAntigravityProvider>() {
        !provider.oauth_tokens.is_empty()
    } else if let Some(provider) = provider.downcast_ref::<XAIOAuthProvider>() {
        !provider.oauth_tokens.is_empty()
    } else if let Some(provider) = provider.downcast_ref::<GitHubCopilotProvider>() {
        !provider.oauth_tokens.access_token.is_empty()
    } else {
        false
    }
}

pub(crate) fn start(gcx: &Arc<GlobalContext>) -> [JoinHandle<()>; 2] {
    let shutdown = gcx.shutdown_flag.clone();
    let refresh = gcx.client_state_refresh.clone();
    let weak = Arc::downgrade(gcx);
    let mut closed = gcx.event_bus.shutdown_receiver();
    let project = tokio::spawn(async move {
        let (mut registry_changes, quota_observed) = {
            let Some(gcx) = weak.upgrade() else {
                return;
            };
            let registry = gcx.providers.read().await;
            (registry.subscribe_changes(), registry.quota_observed())
        };
        let mut previous = HashMap::<String, u64>::new();
        let mut first = true;
        loop {
            if shutdown.load(Ordering::Acquire) || *closed.borrow() {
                return;
            }
            if let Some(gcx) = weak.upgrade() {
                let registry = gcx.providers.read().await;
                let revision = registry.instance_revisions();
                let mut cache = gcx.quota_cache.lock().await;
                let mut reset = false;
                for (id, old_revision) in &previous {
                    if revision.get(id) != Some(old_revision) {
                        reset |= cache.forget_displaced_observation(id, revision.get(id));
                    }
                }
                if first || revision != &previous {
                    publish_catalog(&gcx, &registry);
                    crate::event_bus::metadata::changed(&gcx);
                }
                for (id, provider) in registry.iter() {
                    if provider.is_hidden_from_list() {
                        continue;
                    }
                    if !first
                        && revision.get(id) != previous.get(id)
                        && provider.has_credentials()
                        && quota_supported(provider)
                        && provider.base_provider_name() != "xai_oauth"
                    {
                        refresh.quota_refresh.enqueue(Some(id.to_owned()), false);
                    }
                    if let Some(xai) = provider
                        .as_any()
                        .downcast_ref::<crate::providers::xai_oauth::XAIOAuthProvider>(
                    ) {
                        if let Some((captured_at, details)) = xai.captured_quota() {
                            if let Some(observation) =
                                crate::providers::http::project_xai_quota(id, captured_at, details)
                            {
                                reset |= cache
                                    .record_observation(&observation, revision.get(id).copied());
                            }
                        }
                    }
                }
                publish_quota(&gcx, &registry, &cache, reset);
                previous.clone_from(revision);
                first = false;
            } else {
                return;
            }
            tokio::select! {
                _ = closed.changed() => return,
                result = registry_changes.changed() => if result.is_err() { return; },
                _ = quota_observed.notified() => {},
            }
        }
    });
    let refresh = gcx.client_state_refresh.clone();
    let mut closed = gcx.event_bus.shutdown_receiver();
    let weak = Arc::downgrade(gcx);
    let shutdown = gcx.shutdown_flag.clone();
    let refresh_task = tokio::spawn(async move {
        loop {
            if shutdown.load(Ordering::Acquire) || *closed.borrow() {
                return;
            }
            tokio::select! {
                _ = closed.changed() => return,
                _ = refresh.quota_refresh.ready.notified() => {},
            }
            let Some(gcx) = weak.upgrade() else {
                return;
            };
            tokio::select! {
                _ = closed.changed() => return,
                _ = refresh_batch(&gcx, &refresh.quota_refresh) => {},
            }
        }
    });
    [project, refresh_task]
}

async fn refresh_batch(gcx: &Arc<GlobalContext>, queue: &RefreshQueue) {
    let wanted = queue.begin();
    let providers = gcx
        .providers
        .read()
        .await
        .iter()
        .filter_map(|(name, provider)| {
            let base = provider.base_provider_name();
            (!provider.is_hidden_from_list()
                && provider.has_credentials()
                && quota_supported(provider)
                && base != "xai_oauth"
                && (wanted.all || wanted.named.contains(name)))
            .then(|| (name.to_owned(), base.to_owned()))
        })
        .collect::<Vec<_>>();
    let mut probes = futures::stream::iter(providers.into_iter().map(|(name, base)| async move {
        provider_quota_cached(gcx.clone(), &name, &base, true).await;
    }))
    .buffer_unordered(8);
    while probes.next().await.is_some() {}
    queue.finish();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn quota_refresh_requires_worker_auth_and_acknowledges_without_fetch() {
        use axum::{body::Body, http::Request, routing::post, Router};
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        Arc::get_mut(&mut gcx).unwrap().cmdline.daemon_auth_token =
            Some("fixture-worker-token".into());
        let app = AppState::from_gcx(gcx.clone()).await;
        let router = Router::new()
            .route(
                "/v1/providers/quotas/refresh",
                post(handle_v1_provider_quotas_refresh),
            )
            .with_state(app);
        for (token, origin, expected) in [
            (
                "incorrect-token",
                "http://localhost:8080",
                StatusCode::UNAUTHORIZED,
            ),
            (
                "fixture-worker-token",
                "https://cross-origin.invalid",
                StatusCode::ACCEPTED,
            ),
        ] {
            let request = Request::post("/v1/providers/quotas/refresh")
                .header("authorization", format!("Bearer {token}"))
                .header("host", "localhost:8080")
                .header("origin", origin)
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap();
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), expected);
            if expected == StatusCode::ACCEPTED {
                let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
                    serde_json::json!({"accepted": true})
                );
                assert!(
                    gcx.client_state_refresh
                        .quota_refresh
                        .requests
                        .lock()
                        .pending
                        .all
                );
                assert!(gcx.quota_cache.lock().await.is_empty());
            }
        }
    }

    #[test]
    fn explicit_duplicate_coalesces_but_replaced_identity_runs_next() {
        let queue = RefreshQueue::default();
        queue.enqueue(Some("codex".into()), true);
        queue.enqueue(Some("codex".into()), true);
        let first = queue.begin();
        assert_eq!(first.named.len(), 1);
        queue.enqueue(Some("codex".into()), true);
        assert!(queue.requests.lock().pending.named.is_empty());
        queue.enqueue(Some("codex".into()), false);
        queue.finish();
        assert!(queue.begin().named.contains("codex"));
    }
}
