use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use crate::caps::caps::{BaseModelRecord, MODEL_BASE_PROVIDER_HEADER};
use crate::global_context::GlobalContext;
use crate::providers::config_store;
use crate::providers::traits::ProviderTrait;
pub use refact_providers::oauth_refresh::{
    clear_invalid_refresh_token, is_invalid_refresh_token, is_permanent_refresh_error,
    mark_invalid_refresh_token,
};

pub(crate) const OAUTH_AUTH_EPOCH_HEADER: &str = "x-refact-internal-oauth-auth-epoch";
const OAUTH_CAPS_REVISION_HEADER: &str = "x-refact-internal-oauth-caps-revision";

const REFRESH_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(60);
const REFRESH_BEFORE_EXPIRY_MS: i64 = 5 * 60 * 1000;

lazy_static::lazy_static! {
    static ref OAUTH_FAILED_INSTANCES: std::sync::Mutex<HashSet<String>> =
        std::sync::Mutex::new(HashSet::new());
}

fn mark_oauth_failure(instance_id: &str) -> bool {
    OAUTH_FAILED_INSTANCES
        .lock()
        .map(|mut failures| failures.insert(instance_id.to_string()))
        .unwrap_or(true)
}

fn clear_oauth_failure(instance_id: &str) -> bool {
    OAUTH_FAILED_INSTANCES
        .lock()
        .map(|mut failures| failures.remove(instance_id))
        .unwrap_or(false)
}

#[cfg(test)]
fn clear_refresh_tracking_for_test() {
    if let Ok(mut failures) = OAUTH_FAILED_INSTANCES.lock() {
        failures.clear();
    }
}

#[derive(Clone)]
struct OAuthRefreshCandidate<T> {
    instance_id: String,
    display_name: String,
    oauth_tokens: T,
}

fn next_oauth_refresh_delay(
    expiries: impl Iterator<Item = i64>,
    now_ms: i64,
    after_attempt: bool,
) -> Option<std::time::Duration> {
    expiries
        .map(|expires_at| {
            let until_refresh = if expires_at == 0 {
                0
            } else {
                expires_at
                    .saturating_sub(REFRESH_BEFORE_EXPIRY_MS)
                    .saturating_sub(now_ms)
            };
            if until_refresh <= 0 && after_attempt {
                REFRESH_RETRY_DELAY
            } else {
                std::time::Duration::from_millis(until_refresh.max(0) as u64)
            }
        })
        .min()
}

fn refreshable_expiry(instance_id: &str, provider: &dyn ProviderTrait) -> Option<i64> {
    let any = provider.as_any();
    let (refresh, expires) = if let Some(claude) =
        any.downcast_ref::<crate::providers::claude_code::ClaudeCodeProvider>()
    {
        if !claude.supports_oauth() {
            return None;
        }
        let tokens = claude.active_oauth_tokens();
        (&tokens.refresh_token, tokens.expires_at)
    } else if let Some(codex) =
        any.downcast_ref::<crate::providers::openai_codex::OpenAICodexProvider>()
    {
        (
            &codex.oauth_tokens.refresh_token,
            codex.oauth_tokens.expires_at,
        )
    } else if let Some(xai) = any.downcast_ref::<crate::providers::xai_oauth::XAIOAuthProvider>() {
        (&xai.oauth_tokens.refresh_token, xai.oauth_tokens.expires_at)
    } else if let Some(google) =
        any.downcast_ref::<crate::providers::google_antigravity::GoogleAntigravityProvider>()
    {
        (
            &google.oauth_tokens.refresh_token,
            google.oauth_tokens.expires_at,
        )
    } else {
        return None;
    };
    (!refresh.is_empty() && !is_invalid_refresh_token(instance_id, refresh)).then_some(expires)
}

pub async fn oauth_token_refresh_background_task(gcx: Arc<GlobalContext>) {
    let mut changes = gcx.providers.read().await.subscribe_changes();
    let mut after_attempt = false;
    loop {
        let delay = {
            let registry = gcx.providers.read().await;
            if changes.has_changed().unwrap_or(false) {
                changes.borrow_and_update();
                after_attempt = false;
            }
            next_oauth_refresh_delay(
                registry
                    .iter()
                    .filter_map(|(id, provider)| refreshable_expiry(id, provider)),
                chrono::Utc::now().timestamp_millis(),
                after_attempt,
            )
        };
        tokio::select! {
            biased;
            _ = gcx.shutdown.cancelled() => return,
            changed = changes.changed() => {
                if changed.is_err() { return; }
                after_attempt = false;
            }
            _ = async {
                match delay {
                    Some(delay) => tokio::time::sleep(delay).await,
                    None => std::future::pending().await,
                }
            } => {
                tokio::select! {
                    biased;
                    _ = gcx.shutdown.cancelled() => return,
                    _ = refresh_expiring_oauth_tokens(&gcx) => {},
                }
                after_attempt = true;
            }
        }
    }
}

pub(crate) async fn refresh_expiring_oauth_tokens(gcx: &Arc<GlobalContext>) {
    refresh_expiring_claude_code_tokens(gcx).await;
    let (http_client, config_dir) = { (gcx.http_client.clone(), gcx.config_dir.clone()) };
    try_refresh_openai_codex_instances(gcx, &http_client, &config_dir).await;
    try_refresh_xai_oauth_instances(gcx, &http_client, &config_dir).await;
    try_refresh_google_antigravity_instances(gcx, &http_client, &config_dir).await;
}

pub(crate) async fn refresh_expiring_claude_code_tokens(gcx: &Arc<GlobalContext>) {
    let http_client = gcx.http_client.clone();
    try_refresh_claude_code_instances(gcx, &http_client).await;
}

pub(crate) fn model_oauth_auth_epoch(model: &crate::caps::caps::BaseModelRecord) -> Option<u64> {
    model
        .extra_headers
        .get(OAUTH_AUTH_EPOCH_HEADER)?
        .parse()
        .ok()
}

pub(crate) struct RefreshReceipt {
    pub(crate) provider_id: String,
    pub(crate) auth_epoch: u64,
    pub(crate) instance_revision: u64,
    pub(crate) model: BaseModelRecord,
    expires_at: i64,
    structural_revision: u64,
    base: String,
    /// The caller enforces the selected model's own authority, so unrelated structural
    /// edits of the provider do not invalidate this credential.
    model_pinned: bool,
    /// The selected model's own authority when the receipt was resolved, for pinned
    /// receipts: edits elsewhere on the provider and same-account rotations keep it.
    model_authority: Option<refact_providers::ModelAuthority>,
}

impl RefreshReceipt {
    #[cfg(test)]
    pub(crate) async fn fixture(gcx: &GlobalContext, model: BaseModelRecord) -> Self {
        let (provider_id, _) = model
            .id
            .split_once('/')
            .expect("fixture model has provider prefix");
        let registry = gcx.providers.read().await;
        let base = registry
            .get(provider_id)
            .expect("fixture provider registered")
            .base_provider_name()
            .to_owned();
        Self {
            auth_epoch: registry.auth_epoch(provider_id).unwrap(),
            instance_revision: registry.instance_revisions()[provider_id],
            structural_revision: registry.instance_caps_revision(provider_id).unwrap(),
            provider_id: provider_id.to_owned(),
            model,
            expires_at: i64::MAX,
            base,
            model_pinned: false,
            model_authority: None,
        }
    }

    pub(crate) async fn ensure_current(&self, gcx: &GlobalContext) -> Result<(), String> {
        let authority = &gcx.provider_dispatch_authority;
        let snapshot = authority.snapshot();
        if authority.is_closed() {
            return Err(self.unavailable());
        }
        let current = snapshot.instance(&self.provider_id);
        let unchanged = current.auth_epoch == Some(self.auth_epoch)
            && match self.model_authority {
                // The account is unchanged and so is the model's own authority; the send
                // binds the newest committed bearer.
                Some(pinned) => {
                    let model = crate::caps::provider_model_id(&self.model);
                    snapshot.model_authority(&self.provider_id, model) == Some(pinned)
                }
                None => {
                    current.revision == Some(self.instance_revision)
                        && current.caps_revision == Some(self.structural_revision)
                }
            };
        let now = chrono::Utc::now().timestamp_millis();
        let usable = unchanged
            && match self.model_authority {
                // The send binds the newest committed bearer of this account, so that
                // bearer, not the one this receipt sampled, has to be usable.
                Some(_) => match resolve_oauth_model_in(&self.model, || Some(&*snapshot), true) {
                    Ok(Some(committed)) => committed.usable(),
                    Ok(None) => self.expires_at > now,
                    Err(_) => false,
                },
                // Any rotation refuses an unpinned receipt, so its own credential is the
                // committed one.
                None => self.expires_at > now,
            };
        if !usable {
            return Err(self.unavailable());
        }
        Ok(())
    }

    fn unavailable(&self) -> String {
        format!(
            "OAuth credentials for provider '{}' changed or are unavailable",
            self.provider_id
        )
    }

    fn usable(&self) -> bool {
        !self.bearer().is_empty() && self.expires_at > chrono::Utc::now().timestamp_millis()
    }

    pub(crate) fn bearer(&self) -> &str {
        if matches!(self.base.as_str(), "openai_codex" | "xai_oauth") {
            &self.model.api_key
        } else {
            &self.model.auth_token
        }
    }

    pub(crate) fn structural_revision(&self) -> u64 {
        self.structural_revision
    }
}

/// The newest committed bearer and its expiry for a prepared OAuth model, checked in
/// `snapshot` against the model's auth epoch. The caller verifies the model's own
/// dispatch authority in the same snapshot.
pub(crate) fn committed_oauth_bearer(
    snapshot: &refact_providers::ProviderDispatchSnapshot,
    model: &BaseModelRecord,
) -> Result<Option<(String, i64)>, String> {
    Ok(resolve_oauth_model_in(model, || Some(snapshot), true)?
        .map(|receipt| (receipt.bearer().to_owned(), receipt.expires_at)))
}

pub(crate) async fn resolve_live_oauth_model(
    gcx: &GlobalContext,
    model: &BaseModelRecord,
) -> Result<Option<BaseModelRecord>, String> {
    let receipt = resolve_oauth_model(gcx, model, false)?;
    if let Some(receipt) = &receipt {
        if !receipt.usable() {
            return Err(receipt.unavailable());
        }
        receipt.ensure_current(gcx).await?;
    }
    Ok(receipt.map(|receipt| receipt.model))
}

fn resolve_oauth_model(
    gcx: &GlobalContext,
    model: &BaseModelRecord,
    model_pinned: bool,
) -> Result<Option<RefreshReceipt>, String> {
    let authority = &gcx.provider_dispatch_authority;
    let snapshot = || (!authority.is_closed()).then(|| authority.snapshot());
    resolve_oauth_model_in(model, snapshot, model_pinned)
}

fn resolve_oauth_model_in<
    S: std::ops::Deref<Target = refact_providers::ProviderDispatchSnapshot>,
>(
    model: &BaseModelRecord,
    snapshot: impl FnOnce() -> Option<S>,
    model_pinned: bool,
) -> Result<Option<RefreshReceipt>, String> {
    use crate::providers::claude_code::CLAUDE_CODE_OAUTH_EXPIRES_AT_HEADER;
    use refact_core::claude_backend::{
        ClaudeAuthType, ClaudeBackend, ClaudeTransportConfig, CLAUDE_TRANSPORT_HEADER,
    };

    if !model.extra_headers.contains_key(OAUTH_AUTH_EPOCH_HEADER) {
        return Ok(None);
    }
    let Some((id, _)) = model.id.split_once('/') else {
        return Ok(None);
    };
    let base = model
        .extra_headers
        .get(MODEL_BASE_PROVIDER_HEADER)
        .map(String::as_str)
        .unwrap_or(id);
    let mut console_transport = None;
    if base == "claude_code"
        && !model
            .extra_headers
            .contains_key(CLAUDE_CODE_OAUTH_EXPIRES_AT_HEADER)
    {
        console_transport = model
            .extra_headers
            .get(CLAUDE_TRANSPORT_HEADER)
            .map(|raw| {
                serde_json::from_str::<ClaudeTransportConfig>(raw)
                    .map_err(|_| "Invalid internal Claude transport configuration".to_owned())
            })
            .transpose()?
            .filter(|config| {
                config.backend == ClaudeBackend::Anthropic
                    && config.auth_type == ClaudeAuthType::Oauth
            });
        if console_transport.is_none() {
            return Ok(None);
        }
    }
    if !matches!(
        base,
        "openai_codex" | "xai_oauth" | "google_antigravity" | "claude_code"
    ) {
        return Ok(None);
    }

    let missing = || format!("OAuth credentials for provider '{id}' changed or are unavailable");
    let snapshot = snapshot().ok_or_else(missing)?;
    let current = snapshot.instance(id);
    let auth_epoch = model_oauth_auth_epoch(model).ok_or_else(missing)?;
    if current.auth_epoch != Some(auth_epoch) {
        return Err(missing());
    }
    let instance_revision = current.revision.ok_or_else(missing)?;
    let structural_revision = current.caps_revision.ok_or_else(missing)?;
    let model_authority = if model_pinned {
        let model = crate::caps::provider_model_id(model);
        Some(snapshot.model_authority(id, model).ok_or_else(missing)?)
    } else {
        None
    };
    let provider_pinned = model
        .provider_caps_revision
        .is_some_and(|pinned| pinned != structural_revision)
        || model
            .extra_headers
            .get(OAUTH_CAPS_REVISION_HEADER)
            .is_some_and(|pinned| pinned.parse::<u64>().ok() != Some(structural_revision));
    if provider_pinned && !model_pinned {
        return Err(missing());
    }
    let credential = snapshot
        .oauth_credential(id)
        .filter(|credential| {
            credential.base == base && credential.claude_console == console_transport.is_some()
        })
        .ok_or_else(missing)?;
    let token = credential.access_token.clone();
    let expires_at = credential.expires_at;
    drop(snapshot);

    let mut result = model.clone();
    result.extra_headers.insert(
        OAUTH_CAPS_REVISION_HEADER.to_owned(),
        structural_revision.to_string(),
    );
    if base == "claude_code" {
        if let Some(mut config) = console_transport {
            config.auth_token = Some(token.clone());
            result.extra_headers.insert(
                CLAUDE_TRANSPORT_HEADER.to_owned(),
                serde_json::to_string(&config)
                    .map_err(|_| "Invalid internal Claude transport configuration")?,
            );
        } else {
            result.extra_headers.insert(
                CLAUDE_CODE_OAUTH_EXPIRES_AT_HEADER.to_owned(),
                expires_at.to_string(),
            );
        }
    }
    if matches!(base, "openai_codex" | "xai_oauth") {
        result.api_key = token;
    } else {
        result.auth_token = token;
    }
    Ok(Some(RefreshReceipt {
        provider_id: id.to_owned(),
        auth_epoch,
        instance_revision,
        model: result,
        expires_at,
        structural_revision,
        base: base.to_owned(),
        model_pinned,
        model_authority,
    }))
}

#[derive(Clone, Copy)]
struct RefreshStamp {
    epoch: u64,
    structural_revision: Option<u64>,
}

impl RefreshStamp {
    fn matches(self, registry: &crate::providers::ProviderRegistry, id: &str) -> bool {
        registry.auth_epoch(id) == Some(self.epoch)
            && self
                .structural_revision
                .is_none_or(|revision| registry.instance_caps_revision(id) == Some(revision))
    }
}

impl RefreshReceipt {
    fn stamp(&self) -> RefreshStamp {
        RefreshStamp {
            epoch: self.auth_epoch,
            structural_revision: (!self.model_pinned).then_some(self.structural_revision),
        }
    }
}

async fn current_refresh_stamp(gcx: &GlobalContext, id: &str, stamp: Option<RefreshStamp>) -> bool {
    let Some(stamp) = stamp else {
        return true;
    };
    let registry = gcx.providers.read().await;
    stamp.matches(&registry, id)
}

fn refresh_allowed(id: &str, token: &str, status: Option<reqwest::StatusCode>) -> bool {
    !token.is_empty()
        && !is_invalid_refresh_token(id, token)
        && status.is_none_or(|status| {
            matches!(
                status,
                reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
            )
        })
}

pub(crate) async fn prepare_oauth_dispatch_receipt(
    gcx: &Arc<GlobalContext>,
    model: &BaseModelRecord,
) -> Result<Option<RefreshReceipt>, String> {
    prepare_oauth_receipt(gcx, model, false).await
}

/// For a caller that enforces the selected model's own dispatch authority.
pub(crate) async fn prepare_pinned_oauth_dispatch_receipt(
    gcx: &Arc<GlobalContext>,
    model: &BaseModelRecord,
) -> Result<Option<RefreshReceipt>, String> {
    prepare_oauth_receipt(gcx, model, true).await
}

async fn prepare_oauth_receipt(
    gcx: &Arc<GlobalContext>,
    model: &BaseModelRecord,
    model_pinned: bool,
) -> Result<Option<RefreshReceipt>, String> {
    let Some(receipt) = resolve_oauth_model(gcx, model, model_pinned)? else {
        return Ok(None);
    };
    if receipt.usable() {
        return Ok(Some(receipt));
    }
    let unavailable = receipt.unavailable();
    refresh_oauth_for_dispatch(gcx, receipt, model, None)
        .await?
        .map(Some)
        .ok_or(unavailable)
}

#[cfg(test)]
pub(crate) async fn refresh_oauth_model_for_retry(
    gcx: &Arc<GlobalContext>,
    model: &BaseModelRecord,
    status: reqwest::StatusCode,
) -> Result<Option<RefreshReceipt>, String> {
    refresh_model_for_retry(gcx, model, status, false).await
}

/// For a caller that enforces the selected model's own dispatch authority.
pub(crate) async fn refresh_pinned_oauth_model_for_retry(
    gcx: &Arc<GlobalContext>,
    model: &BaseModelRecord,
    status: reqwest::StatusCode,
) -> Result<Option<RefreshReceipt>, String> {
    refresh_model_for_retry(gcx, model, status, true).await
}

async fn refresh_model_for_retry(
    gcx: &Arc<GlobalContext>,
    model: &BaseModelRecord,
    status: reqwest::StatusCode,
    model_pinned: bool,
) -> Result<Option<RefreshReceipt>, String> {
    if !matches!(
        status,
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
    ) {
        return Ok(None);
    }
    let Some(receipt) = resolve_oauth_model(gcx, model, model_pinned)? else {
        return Ok(None);
    };
    refresh_oauth_for_dispatch(gcx, receipt, model, Some(status)).await
}

async fn refresh_oauth_for_dispatch(
    gcx: &Arc<GlobalContext>,
    receipt: RefreshReceipt,
    rejected: &BaseModelRecord,
    status: Option<reqwest::StatusCode>,
) -> Result<Option<RefreshReceipt>, String> {
    use refact_core::claude_backend::{ClaudeTransportConfig, CLAUDE_TRANSPORT_HEADER};
    let id = &receipt.provider_id;
    let stamp = Some(receipt.stamp());
    let client = &gcx.http_client;
    let rejected_bearer = if matches!(receipt.base.as_str(), "openai_codex" | "xai_oauth") {
        rejected.api_key.clone()
    } else if receipt.base == "claude_code" && rejected.auth_token.is_empty() {
        rejected
            .extra_headers
            .get(CLAUDE_TRANSPORT_HEADER)
            .and_then(|raw| serde_json::from_str::<ClaudeTransportConfig>(raw).ok())
            .and_then(|config| config.auth_token)
            .unwrap_or_default()
    } else {
        rejected.auth_token.clone()
    };
    let refreshed = match receipt.base.as_str() {
        "openai_codex" => {
            refresh_codex_with_stamp(gcx, client, id, status, &rejected_bearer, stamp, || async {
                Ok(())
            })
            .await?
            .is_some()
        }
        "claude_code" => {
            refresh_claude_with_stamp(gcx, client, id, &rejected_bearer, None, status, stamp)
                .await?
                .is_some()
        }
        "xai_oauth" | "google_antigravity"
            if status.is_some_and(|s| s != reqwest::StatusCode::UNAUTHORIZED) =>
        {
            false
        }
        "xai_oauth" => refresh_xai_for_dispatch(gcx, &receipt, status, &rejected_bearer).await?,
        "google_antigravity" => {
            refresh_antigravity_for_dispatch(gcx, &receipt, status, &rejected_bearer).await?
        }
        _ => unreachable!(),
    };
    if !refreshed {
        return Ok(None);
    }
    let renewed = resolve_oauth_model(gcx, &receipt.model, receipt.model_pinned)?
        .ok_or_else(|| receipt.unavailable())?;
    if !renewed.usable()
        || (!receipt.model_pinned && renewed.structural_revision != receipt.structural_revision)
    {
        return Err(renewed.unavailable());
    }
    Ok(Some(renewed))
}

async fn dispatch_tokens<T>(
    gcx: &GlobalContext,
    receipt: &RefreshReceipt,
    get: impl FnOnce(&dyn ProviderTrait) -> Option<T>,
) -> Result<T, String> {
    let registry = gcx.providers.read().await;
    if !receipt.stamp().matches(&registry, &receipt.provider_id) {
        return Err(receipt.unavailable());
    }
    registry
        .get(&receipt.provider_id)
        .and_then(get)
        .ok_or_else(|| receipt.unavailable())
}

async fn refresh_xai_for_dispatch(
    gcx: &Arc<GlobalContext>,
    receipt: &RefreshReceipt,
    status: Option<reqwest::StatusCode>,
    rejected: &str,
) -> Result<bool, String> {
    use crate::providers::xai_oauth::XAIOAuthProvider;
    let _guard = XAIOAuthProvider::lock_refresh_guard().await?;
    let id = &receipt.provider_id;
    let tokens = dispatch_tokens(gcx, receipt, |p| {
        p.as_any()
            .downcast_ref::<XAIOAuthProvider>()
            .map(|p| p.oauth_tokens.clone())
    })
    .await?;
    if tokens.has_valid_access_token() && (status.is_none() || tokens.access_token != rejected) {
        return Ok(true);
    }
    if !refresh_allowed(id, &tokens.refresh_token, status) {
        return Ok(false);
    }
    let refreshed = refresh_xai_access_token(&gcx.http_client, &tokens.refresh_token).await;
    let (access, refresh, expires) = match &refreshed {
        Ok(t) => (
            t.access_token.as_str(),
            t.refresh_token.as_str(),
            t.expires_at,
        ),
        Err(error) if is_permanent_refresh_error(error) => ("", "", 0),
        Err(error) => return Err(error.clone()),
    };
    if !save_xai_refreshed_tokens_checked(
        gcx,
        &gcx.config_dir,
        id,
        &tokens,
        access,
        refresh,
        expires,
        Some(receipt.stamp()),
    )
    .await?
    {
        return Err(receipt.unavailable());
    }
    if refreshed.is_err() {
        mark_invalid_refresh_token(id, &tokens.refresh_token);
    }
    refreshed.map(|_| true)
}

async fn refresh_antigravity_for_dispatch(
    gcx: &Arc<GlobalContext>,
    receipt: &RefreshReceipt,
    status: Option<reqwest::StatusCode>,
    rejected: &str,
) -> Result<bool, String> {
    use crate::providers::google_antigravity::GoogleAntigravityProvider;
    let _guard = GoogleAntigravityProvider::lock_refresh_guard().await?;
    let id = &receipt.provider_id;
    let tokens = dispatch_tokens(gcx, receipt, |p| {
        p.as_any()
            .downcast_ref::<GoogleAntigravityProvider>()
            .map(|p| p.oauth_tokens.clone())
    })
    .await?;
    if !tokens.access_token.is_empty()
        && tokens.expires_at > chrono::Utc::now().timestamp_millis()
        && (status.is_none() || tokens.access_token != rejected)
    {
        return Ok(true);
    }
    if !refresh_allowed(id, &tokens.refresh_token, status) {
        return Ok(false);
    }
    let refreshed = refresh_antigravity_access_token(&gcx.http_client, &tokens.refresh_token).await;
    let (access, refresh, expires, project) = match &refreshed {
        Ok(t) => (
            t.access_token.as_str(),
            t.refresh_token.as_str(),
            t.expires_at,
            if t.project_id.is_empty() {
                tokens.project_id.as_str()
            } else {
                t.project_id.as_str()
            },
        ),
        Err(error) if is_permanent_refresh_error(error) => ("", "", 0, tokens.project_id.as_str()),
        Err(error) => return Err(error.clone()),
    };
    if !save_google_antigravity_refreshed_tokens_checked(
        gcx,
        &gcx.config_dir,
        id,
        &tokens,
        access,
        refresh,
        expires,
        project,
        Some(receipt.stamp()),
    )
    .await?
    {
        return Err(receipt.unavailable());
    }
    if refreshed.is_err() {
        mark_invalid_refresh_token(id, &tokens.refresh_token);
    }
    refreshed.map(|_| true)
}

#[cfg(test)]
tokio::task_local! { static OAUTH_REFRESH_TEST_URL: String; }

#[cfg(test)]
pub(crate) async fn with_oauth_refresh_url_for_test<T>(
    url: String,
    future: impl std::future::Future<Output = T>,
) -> T {
    let parsed = reqwest::Url::parse(&url).expect("valid test OAuth refresh URL");
    assert!(parsed
        .host_str()
        .is_some_and(|host| host == "127.0.0.1" || host == "[::1]"));
    OAUTH_REFRESH_TEST_URL.scope(url, future).await
}

#[cfg(test)]
async fn test_access_token(
    client: &reqwest::Client,
    refresh_token: &str,
) -> Option<Result<(serde_json::Value, String, String, i64), String>> {
    let url = OAUTH_REFRESH_TEST_URL.try_with(Clone::clone).ok()?;
    Some(
        async {
            let response = client
                .post(url)
                .form(&[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", refresh_token),
                ])
                .send()
                .await
                .map_err(|error| error.to_string())?;
            let status = response.status();
            if !status.is_success() {
                return Err(format!(
                    "Token refresh failed ({status}): {}",
                    response.text().await.unwrap_or_default()
                ));
            }
            let body: serde_json::Value =
                response.json().await.map_err(|error| error.to_string())?;
            let access = body
                .get("access_token")
                .and_then(serde_json::Value::as_str)
                .ok_or("Missing access_token")?
                .to_owned();
            let refresh = body
                .get("refresh_token")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(refresh_token)
                .to_owned();
            let expires = chrono::Utc::now().timestamp_millis().saturating_add(
                body.get("expires_in")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(3600)
                    .saturating_mul(1000),
            );
            Ok((body, access, refresh, expires))
        }
        .await,
    )
}

async fn refresh_codex_access_token(
    client: &reqwest::Client,
    refresh_token: &str,
) -> Result<crate::providers::openai_codex_oauth::OAuthTokens, String> {
    use crate::providers::openai_codex_oauth as oauth;
    #[cfg(test)]
    if let Some(tokens) = test_access_token(client, refresh_token).await {
        return tokens.map(
            |(body, access_token, refresh_token, expires_at)| oauth::OAuthTokens {
                access_token,
                refresh_token,
                expires_at,
                chatgpt_account_id: body
                    .get("chatgpt_account_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            },
        );
    }
    oauth::refresh_access_token(client, refresh_token).await
}

async fn refresh_claude_access_token(
    client: &reqwest::Client,
    refresh_token: &str,
    mode: &crate::providers::claude_code_oauth::OAuthMode,
) -> Result<crate::providers::claude_code_oauth::OAuthTokens, String> {
    use crate::providers::claude_code_oauth as oauth;
    #[cfg(test)]
    if let Some(tokens) = test_access_token(client, refresh_token).await {
        return tokens.map(
            |(body, access_token, refresh_token, expires_at)| oauth::OAuthTokens {
                access_token,
                refresh_token,
                expires_at,
                oauth_mode: Some(mode.clone()),
                workspace_id: body
                    .pointer("/organization/uuid")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned),
            },
        );
    }
    oauth::refresh_access_token_for_mode(client, refresh_token, mode).await
}

async fn refresh_xai_access_token(
    client: &reqwest::Client,
    refresh_token: &str,
) -> Result<crate::providers::xai_oauth_flow::OAuthTokens, String> {
    use crate::providers::xai_oauth_flow as oauth;
    #[cfg(test)]
    if let Some(tokens) = test_access_token(client, refresh_token).await {
        return tokens.map(
            |(_, access_token, refresh_token, expires_at)| oauth::OAuthTokens {
                access_token,
                refresh_token,
                expires_at,
            },
        );
    }
    oauth::refresh_access_token(client, refresh_token).await
}

async fn refresh_antigravity_access_token(
    client: &reqwest::Client,
    refresh_token: &str,
) -> Result<crate::providers::google_antigravity_oauth::OAuthTokens, String> {
    use crate::providers::google_antigravity_oauth as oauth;
    #[cfg(test)]
    if let Some(tokens) = test_access_token(client, refresh_token).await {
        return tokens.map(
            |(body, access_token, refresh_token, expires_at)| oauth::OAuthTokens {
                access_token,
                refresh_token,
                expires_at,
                project_id: body
                    .get("project_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            },
        );
    }
    oauth::refresh_access_token(client, refresh_token).await
}

async fn commit_oauth_refresh(
    gcx: &Arc<GlobalContext>,
    config_dir: &Path,
    provider_name: &str,
    expected_stamp: Option<RefreshStamp>,
    same_identity: bool,
    restored_visibility: bool,
    matches_expected: impl Fn(&crate::providers::ProviderRegistry) -> bool,
    update: impl FnOnce(serde_yaml::Value) -> Result<Option<serde_yaml::Value>, String>,
    apply: impl FnOnce(&mut crate::providers::ProviderRegistry, bool) -> bool,
) -> Result<bool, String> {
    let file_guard =
        config_store::lock_provider_config_observation(config_dir, provider_name).await?;
    let (epoch, revision, transaction) = {
        let mut registry = gcx.providers.write().await;
        if expected_stamp.is_some_and(|stamp| !stamp.matches(&registry, provider_name))
            || !matches_expected(&registry)
        {
            return Ok(false);
        }
        let Some(&revision) = registry.instance_revisions().get(provider_name) else {
            return Ok(false);
        };
        (
            registry.auth_epoch(provider_name),
            revision,
            registry.begin_oauth_file_transaction(provider_name),
        )
    };
    let update = config_store::update_provider_oauth_config_if(
        config_dir,
        provider_name,
        &file_guard,
        update,
    )
    .await;
    let (previous, written) = match update {
        Ok(Some(revisions)) => revisions,
        other => {
            drop(transaction);
            drop(file_guard);
            gcx.client_state_refresh.provider_files_changed();
            return other.map(|_| false);
        }
    };
    let (published, invalidate) = {
        let mut registry = gcx.providers.write().await;
        if registry.auth_epoch(provider_name) != epoch
            || registry.instance_revisions().get(provider_name) != Some(&revision)
            || !matches_expected(&registry)
            || !apply(&mut registry, same_identity)
        {
            (false, false)
        } else {
            let acknowledged =
                registry.acknowledge_oauth_rotation(provider_name, previous, written);
            (true, !same_identity || !acknowledged)
        }
    };
    drop(transaction);
    drop(file_guard);
    if !published || invalidate {
        gcx.client_state_refresh.provider_files_changed();
    }
    if invalidate {
        super::http::invalidate_caps(gcx.clone()).await;
    } else if published && restored_visibility {
        crate::global_context::refresh_restored_oauth_caps(gcx.clone(), provider_name.to_owned());
    }
    Ok(published)
}

fn proactive_refresh_can_reuse_newer_expiry(
    rejected_expires_at: Option<i64>,
    rejected_status: Option<reqwest::StatusCode>,
    current_expires_at: i64,
) -> bool {
    rejected_status.is_none()
        && rejected_expires_at.is_some_and(|expires_at| current_expires_at > expires_at)
}

async fn try_refresh_claude_code_instances(
    gcx: &Arc<GlobalContext>,
    http_client: &reqwest::Client,
) {
    let candidates = {
        let registry = gcx.providers.read().await;
        registry
            .iter()
            .filter(|(_, provider)| provider.base_provider_name() == "claude_code")
            .filter_map(|(_, provider)| {
                let claude = provider
                    .as_any()
                    .downcast_ref::<crate::providers::claude_code::ClaudeCodeProvider>()?;
                if !claude.supports_oauth() {
                    return None;
                }
                let oauth_tokens = claude.active_oauth_tokens().clone();
                Some(OAuthRefreshCandidate {
                    instance_id: provider.name().to_string(),
                    display_name: provider.display_name().to_string(),
                    oauth_tokens,
                })
            })
            .collect::<Vec<_>>()
    };

    for candidate in candidates {
        try_refresh_claude_code(gcx, http_client, candidate).await;
    }
}

async fn try_refresh_claude_code(
    gcx: &Arc<GlobalContext>,
    http_client: &reqwest::Client,
    candidate: OAuthRefreshCandidate<crate::providers::claude_code_oauth::OAuthTokens>,
) {
    let oauth_tokens = candidate.oauth_tokens;
    let instance_id = candidate.instance_id;
    let display_name = candidate.display_name;

    if oauth_tokens.is_empty() || oauth_tokens.refresh_token.is_empty() {
        return;
    }

    if !needs_refresh(oauth_tokens.expires_at) {
        return;
    }

    if is_invalid_refresh_token(&instance_id, &oauth_tokens.refresh_token) {
        return;
    }

    tracing::info!(
        "{}: refreshing OAuth token (expires_at={})",
        display_name,
        oauth_tokens.expires_at
    );

    match force_refresh_claude_code_for_retry(
        gcx,
        http_client,
        &instance_id,
        &oauth_tokens.access_token,
        Some(oauth_tokens.expires_at),
        None,
    )
    .await
    {
        Ok(Some(_)) => {
            tracing::info!("{}: OAuth token refreshed successfully", display_name);
            if clear_oauth_failure(&instance_id) {
                let ev = refact_buddy_core::types::make_runtime_event(
                    "connection_restored",
                    &format!("{}: OAuth token refreshed", display_name),
                    "provider",
                    &format!("oauth_{}", instance_id),
                    "completed",
                    None,
                );
                crate::app_state::AppState::from_gcx((*gcx).clone())
                    .await
                    .buddy_event_sink
                    .enqueue_event_unattributed(ev)
                    .await;
            }
        }
        Ok(None) => {}
        Err(e) => {
            let first_failure = mark_oauth_failure(&instance_id);
            if is_permanent_refresh_error(&e) {
                mark_invalid_refresh_token(&instance_id, &oauth_tokens.refresh_token);
                if first_failure {
                    tracing::warn!(
                        "{}: OAuth refresh token is invalid; clearing saved OAuth tokens. Please log in again: {}",
                        display_name,
                        e
                    );
                } else {
                    tracing::debug!(
                        "{}: OAuth refresh token is still invalid: {}",
                        display_name,
                        e
                    );
                }
                if first_failure {
                    let ev = refact_buddy_core::types::make_runtime_event(
                        "connection_lost",
                        &format!("{} OAuth expired — please log in again", display_name),
                        "provider",
                        &format!("oauth_{}", instance_id),
                        "failed",
                        Some("high"),
                    );
                    crate::app_state::AppState::from_gcx((*gcx).clone())
                        .await
                        .buddy_event_sink
                        .enqueue_event_unattributed(ev)
                        .await;
                }
                return;
            }
            if first_failure {
                tracing::warn!("{}: OAuth token refresh failed: {}", display_name, e);
                let ev = refact_buddy_core::types::make_runtime_event(
                    "connection_lost",
                    &format!("{}: OAuth refresh failed", display_name),
                    "provider",
                    &format!("oauth_{}", instance_id),
                    "failed",
                    Some("high"),
                );
                crate::app_state::AppState::from_gcx((*gcx).clone())
                    .await
                    .buddy_event_sink
                    .enqueue_event_unattributed(ev)
                    .await;
            } else {
                tracing::debug!("{}: OAuth token refresh still failing: {}", display_name, e);
            }
        }
    }
}

pub async fn force_refresh_claude_code_for_retry(
    gcx: &Arc<GlobalContext>,
    http_client: &reqwest::Client,
    provider_name: &str,
    rejected_access_token: &str,
    rejected_expires_at: Option<i64>,
    rejected_status: Option<reqwest::StatusCode>,
) -> Result<Option<crate::providers::claude_code::ClaudeCodeProvider>, String> {
    force_refresh_claude_code_for_retry_checked(
        gcx,
        http_client,
        provider_name,
        rejected_access_token,
        rejected_expires_at,
        rejected_status,
        None,
    )
    .await
}

pub(crate) async fn force_refresh_claude_code_for_retry_checked(
    gcx: &Arc<GlobalContext>,
    http_client: &reqwest::Client,
    provider_name: &str,
    rejected_access_token: &str,
    rejected_expires_at: Option<i64>,
    rejected_status: Option<reqwest::StatusCode>,
    expected_auth_epoch: Option<u64>,
) -> Result<Option<crate::providers::claude_code::ClaudeCodeProvider>, String> {
    refresh_claude_with_stamp(
        gcx,
        http_client,
        provider_name,
        rejected_access_token,
        rejected_expires_at,
        rejected_status,
        expected_auth_epoch.map(|epoch| RefreshStamp {
            epoch,
            structural_revision: None,
        }),
    )
    .await
}

async fn refresh_claude_with_stamp(
    gcx: &Arc<GlobalContext>,
    http_client: &reqwest::Client,
    provider_name: &str,
    rejected_access_token: &str,
    rejected_expires_at: Option<i64>,
    rejected_status: Option<reqwest::StatusCode>,
    expected_stamp: Option<RefreshStamp>,
) -> Result<Option<crate::providers::claude_code::ClaudeCodeProvider>, String> {
    let refresh_guard =
        crate::providers::claude_code::ClaudeCodeProvider::lock_refresh_guard().await?;
    let config_dir = gcx.config_dir.clone();
    let oauth_file_guard =
        config_store::lock_provider_oauth_file(&config_dir, provider_name).await?;
    let (mut provider, config_dir) = {
        let registry = gcx.providers.read().await;
        if expected_stamp.is_some_and(|stamp| !stamp.matches(&registry, provider_name)) {
            return Err("Claude Code credential identity changed; retry the request".into());
        }
        let provider = registry
            .get(provider_name)
            .and_then(|provider| {
                provider
                    .as_any()
                    .downcast_ref::<crate::providers::claude_code::ClaudeCodeProvider>()
            })
            .cloned();
        (provider, gcx.config_dir.clone())
    };
    let Some(mut provider) = provider.take() else {
        return Ok(None);
    };
    if !provider.supports_oauth() {
        return Ok(None);
    }
    sync_claude_code_tokens_from_disk(gcx, &config_dir, provider_name, &mut provider).await?;
    if !current_refresh_stamp(gcx, provider_name, expected_stamp).await {
        return Err("Claude Code credential identity changed; retry the request".into());
    }

    if !provider.active_oauth_tokens().is_expired()
        && provider
            .access_token_changed_since_rejection(rejected_access_token)
            .is_some()
    {
        return Ok(Some(provider));
    }
    if proactive_refresh_can_reuse_newer_expiry(
        rejected_expires_at,
        rejected_status,
        provider.active_oauth_tokens().expires_at,
    ) {
        return Ok(Some(provider));
    }

    if let Some(status) = rejected_status {
        if !crate::providers::claude_code::ClaudeCodeProvider::should_force_refresh_for_status(
            status,
            &provider.active_oauth_tokens().refresh_token,
            false,
        ) {
            return Ok(None);
        }
    } else {
        if !needs_refresh(provider.active_oauth_tokens().expires_at) {
            return Ok(Some(provider));
        }
        if provider.active_oauth_tokens().refresh_token.is_empty() {
            return Ok(None);
        }
    }

    if is_invalid_refresh_token(provider_name, &provider.active_oauth_tokens().refresh_token) {
        return Ok(None);
    }
    let mode = provider.oauth_mode().ok_or("Claude login mode changed")?;
    let previous_tokens = provider.active_oauth_tokens().clone();
    let mut refreshed_tokens = match refresh_claude_access_token(
        http_client,
        &previous_tokens.refresh_token,
        &mode,
    )
    .await
    {
        Ok(tokens) => tokens,
        Err(error) if is_permanent_refresh_error(&error) => {
            let cleared = save_claude_code_refreshed_tokens_checked(
                gcx,
                &config_dir,
                provider_name,
                &previous_tokens,
                &mode,
                &crate::providers::claude_code_oauth::OAuthTokens::default(),
                expected_stamp,
            )
            .await?;
            if !cleared {
                if expected_stamp.is_some() {
                    return Err("Claude Code credential identity changed; retry the request".into());
                }
                return Ok(current_claude_code_provider(gcx, provider_name).await);
            }
            mark_invalid_refresh_token(provider_name, &previous_tokens.refresh_token);
            drop(oauth_file_guard);
            drop(refresh_guard);
            return Err(format!(
                "Claude Code OAuth refresh token is invalid. Please log in again in Claude Code provider settings: {}",
                error
            ));
        }
        Err(error) => return Err(format!("Claude Code OAuth refresh failed: {}", error)),
    };

    if refreshed_tokens.workspace_id.is_none() {
        refreshed_tokens.workspace_id = previous_tokens.workspace_id.clone();
    }
    if !save_claude_code_refreshed_tokens_checked(
        gcx,
        &config_dir,
        provider_name,
        &previous_tokens,
        &mode,
        &refreshed_tokens,
        expected_stamp,
    )
    .await?
    {
        if expected_stamp.is_some() {
            return Err("Claude Code credential identity changed; retry the request".into());
        }
        return Ok(current_claude_code_provider(gcx, provider_name).await);
    }

    if (!current_refresh_stamp(gcx, provider_name, expected_stamp).await)
        || (rejected_status.is_some()
            && refreshed_tokens.workspace_id != previous_tokens.workspace_id)
    {
        return Err("Claude Code workspace changed during OAuth refresh; retry the request".into());
    }
    provider.set_active_oauth_tokens(refreshed_tokens);
    drop(oauth_file_guard);
    drop(refresh_guard);
    Ok(Some(provider))
}

async fn sync_claude_code_tokens_from_disk(
    gcx: &Arc<GlobalContext>,
    config_dir: &Path,
    provider_name: &str,
    provider: &mut crate::providers::claude_code::ClaudeCodeProvider,
) -> Result<(), String> {
    let file_guard =
        config_store::lock_provider_config_observation(config_dir, provider_name).await?;
    let (epoch, revision) = {
        let registry = gcx.providers.read().await;
        let revision = registry.instance_revisions().get(provider_name).copied();
        (registry.auth_epoch(provider_name), revision)
    };
    let Some((yaml, observed)) =
        config_store::read_provider_config_observation(config_dir, provider_name, &file_guard)
            .await?
    else {
        return Ok(());
    };
    let identity = crate::providers::identity::provider_identity_from_yaml(provider_name, &yaml)?;
    if identity.base_provider != "claude_code" {
        gcx.client_state_refresh.provider_files_changed();
        return Err("Provider identity changed; OAuth refresh cancelled".into());
    }
    let mut disk_provider = crate::providers::claude_code::ClaudeCodeProvider::default();
    disk_provider.provider_settings_apply(yaml.clone())?;
    if disk_provider.oauth_mode() != provider.oauth_mode()
        || disk_provider.transport.base_url != provider.transport.base_url
        || disk_provider.transport.oauth_workspace_id != provider.transport.oauth_workspace_id
    {
        gcx.client_state_refresh.provider_files_changed();
        return Err("Claude login identity changed; OAuth refresh cancelled".into());
    }
    let disk_tokens = disk_provider.active_oauth_tokens().clone();
    if &disk_tokens == provider.active_oauth_tokens() {
        return Ok(());
    }

    let previous = provider.active_oauth_tokens();
    let mode = provider.oauth_mode().ok_or("Claude login mode changed")?;
    if disk_tokens
        .oauth_mode
        .as_ref()
        .is_some_and(|saved| saved != &mode)
    {
        return Err("Saved OAuth token mode does not match this backend; log in again".into());
    }
    let same_account = refact_providers::same_claude_oauth_identity(provider, &disk_provider);
    let restored_visibility = previous.is_expired() && !disk_tokens.is_expired();
    let lost_visibility = !previous.is_expired() && disk_tokens.is_expired();
    let display_name = identity
        .display_name
        .as_deref()
        .unwrap_or_else(|| disk_provider.display_name());
    let same_settings =
        refact_providers::same_claude_settings_except_active_oauth(provider, &disk_provider);
    let invalidate = {
        let mut registry = gcx.providers.write().await;
        let unchanged = registry.auth_epoch(provider_name) == epoch
            && registry.instance_revisions().get(provider_name).copied() == revision;
        let current = registry.get(provider_name);
        let metadata_matches =
            current.is_some_and(|current| display_name == current.display_name());
        let tokens_match = current
            .and_then(|current| {
                current
                    .as_any()
                    .downcast_ref::<crate::providers::claude_code::ClaudeCodeProvider>()
            })
            .is_some_and(|current| {
                current.oauth_mode().as_ref() == Some(&mode)
                    && claude_tokens_match(current.active_oauth_tokens(), previous, &mode)
            });
        if !unchanged || !tokens_match {
            return Err("Claude Code provider changed during OAuth refresh".into());
        }
        {
            let mut entry = registry
                .get_mut_for_oauth_rotation(provider_name, same_account)
                .ok_or("Claude Code provider changed during OAuth refresh")?;
            let current = entry
                .as_any_mut()
                .downcast_mut::<crate::providers::claude_code::ClaudeCodeProvider>()
                .ok_or("Claude Code provider changed during OAuth refresh")?;
            current.set_active_oauth_tokens(disk_tokens.clone());
        }
        if same_settings && metadata_matches {
            registry.record_disk_digest(provider_name, observed);
        }
        !same_account || !same_settings || !metadata_matches || lost_visibility
    };
    drop(file_guard);
    if invalidate {
        super::http::invalidate_caps(gcx.clone()).await;
        gcx.client_state_refresh.provider_files_changed();
    } else if restored_visibility {
        crate::global_context::refresh_restored_oauth_caps(gcx.clone(), provider_name.to_owned());
    }
    provider.set_active_oauth_tokens(disk_tokens);
    Ok(())
}

pub(crate) async fn refresh_claude_code_instance_if_needed(
    gcx: &Arc<GlobalContext>,
    provider_name: &str,
) -> Result<(), String> {
    let tokens = {
        let registry = gcx.providers.read().await;
        registry
            .get(provider_name)
            .and_then(|provider| {
                provider
                    .as_any()
                    .downcast_ref::<crate::providers::claude_code::ClaudeCodeProvider>()
            })
            .filter(|provider| provider.supports_oauth())
            .map(|provider| provider.active_oauth_tokens().clone())
    };
    let Some(tokens) = tokens else {
        return Ok(());
    };
    if !needs_refresh(tokens.expires_at) {
        return Ok(());
    }
    force_refresh_claude_code_for_retry(
        gcx,
        &gcx.http_client,
        provider_name,
        &tokens.access_token,
        Some(tokens.expires_at),
        None,
    )
    .await
    .map(|_| ())
}

async fn current_claude_code_provider(
    gcx: &Arc<GlobalContext>,
    provider_name: &str,
) -> Option<crate::providers::claude_code::ClaudeCodeProvider> {
    gcx.providers
        .read()
        .await
        .get(provider_name)
        .and_then(|provider| {
            provider
                .as_any()
                .downcast_ref::<crate::providers::claude_code::ClaudeCodeProvider>()
        })
        .cloned()
}

fn claude_tokens_match(
    current: &crate::providers::claude_code_oauth::OAuthTokens,
    expected: &crate::providers::claude_code_oauth::OAuthTokens,
    mode: &crate::providers::claude_code_oauth::OAuthMode,
) -> bool {
    let mut current = current.clone();
    let mut expected = expected.clone();
    current.oauth_mode.get_or_insert_with(|| mode.clone());
    expected.oauth_mode.get_or_insert_with(|| mode.clone());
    current == expected
}

#[cfg(test)]
async fn save_claude_code_refreshed_tokens(
    gcx: &Arc<GlobalContext>,
    config_dir: &std::path::Path,
    provider_name: &str,
    expected_tokens: &crate::providers::claude_code_oauth::OAuthTokens,
    mode: &crate::providers::claude_code_oauth::OAuthMode,
    refreshed_tokens: &crate::providers::claude_code_oauth::OAuthTokens,
) -> Result<bool, String> {
    save_claude_code_refreshed_tokens_checked(
        gcx,
        config_dir,
        provider_name,
        expected_tokens,
        mode,
        refreshed_tokens,
        None,
    )
    .await
}

async fn save_claude_code_refreshed_tokens_checked(
    gcx: &Arc<GlobalContext>,
    config_dir: &std::path::Path,
    provider_name: &str,
    expected_tokens: &crate::providers::claude_code_oauth::OAuthTokens,
    mode: &crate::providers::claude_code_oauth::OAuthMode,
    refreshed_tokens: &crate::providers::claude_code_oauth::OAuthTokens,
    expected_stamp: Option<RefreshStamp>,
) -> Result<bool, String> {
    let field = if *mode == crate::providers::claude_code_oauth::OAuthMode::Console {
        "console_oauth_tokens"
    } else {
        "oauth_tokens"
    };
    commit_oauth_refresh(
        gcx,
        config_dir,
        provider_name,
        expected_stamp,
        !expected_tokens.access_token.is_empty()
            && !refreshed_tokens.access_token.is_empty()
            && expected_tokens.workspace_id == refreshed_tokens.workspace_id,
        expected_tokens.is_expired()
            && (!refreshed_tokens.access_token.is_empty() && !refreshed_tokens.is_expired()),
        |registry| {
            registry
                .get(provider_name)
                .and_then(|provider| {
                    provider
                        .as_any()
                        .downcast_ref::<crate::providers::claude_code::ClaudeCodeProvider>()
                })
                .is_some_and(|provider| {
                    provider.oauth_mode().as_ref() == Some(mode)
                        && claude_tokens_match(
                            provider.active_oauth_tokens(),
                            expected_tokens,
                            mode,
                        )
                })
        },
        |value| {
            let mut yaml_map = value.as_mapping().cloned().ok_or_else(|| {
                "Config file root is not a YAML mapping. Cannot safely patch.".to_string()
            })?;
            let identity = crate::providers::identity::provider_identity_from_yaml(
                provider_name,
                &serde_yaml::Value::Mapping(yaml_map.clone()),
            )?;
            if identity.base_provider != "claude_code" {
                return Ok(None);
            }
            let mut disk_provider = crate::providers::claude_code::ClaudeCodeProvider::default();
            disk_provider.provider_settings_apply(serde_yaml::Value::Mapping(yaml_map.clone()))?;
            if disk_provider.oauth_mode().as_ref() != Some(mode) {
                return Ok(None);
            }
            let current_tokens = disk_provider.active_oauth_tokens().clone();
            if !claude_tokens_match(&current_tokens, expected_tokens, mode) {
                return Ok(None);
            }

            yaml_map.insert(
                serde_yaml::Value::String(field.to_string()),
                serde_yaml::to_value(refreshed_tokens)
                    .map_err(|error| format!("Failed to serialize OAuth tokens: {}", error))?,
            );
            Ok(Some(serde_yaml::Value::Mapping(yaml_map)))
        },
        |registry, same_identity| {
            let Some(mut entry) = registry.get_mut_for_oauth_rotation(provider_name, same_identity)
            else {
                return false;
            };
            entry
                .as_any_mut()
                .downcast_mut::<crate::providers::claude_code::ClaudeCodeProvider>()
                .filter(|provider| {
                    provider.oauth_mode().as_ref() == Some(mode)
                        && claude_tokens_match(
                            provider.active_oauth_tokens(),
                            expected_tokens,
                            mode,
                        )
                })
                .map(|provider| {
                    provider.set_active_oauth_tokens(refreshed_tokens.clone());
                })
                .is_some()
        },
    )
    .await
}

pub(crate) async fn refresh_codex_for_dispatch<Fut>(
    gcx: &Arc<GlobalContext>,
    http_client: &reqwest::Client,
    provider_name: &str,
    status: Option<reqwest::StatusCode>,
    rejected_access_token: &str,
    expected_auth_epoch: Option<u64>,
    verify: impl FnOnce() -> Fut,
) -> Result<Option<String>, String>
where
    Fut: std::future::Future<Output = Result<(), String>>,
{
    refresh_codex_with_stamp(
        gcx,
        http_client,
        provider_name,
        status,
        rejected_access_token,
        expected_auth_epoch.map(|epoch| RefreshStamp {
            epoch,
            structural_revision: None,
        }),
        verify,
    )
    .await
}

async fn refresh_codex_with_stamp<Fut>(
    gcx: &Arc<GlobalContext>,
    http_client: &reqwest::Client,
    provider_name: &str,
    status: Option<reqwest::StatusCode>,
    rejected_access_token: &str,
    expected_stamp: Option<RefreshStamp>,
    verify: impl FnOnce() -> Fut,
) -> Result<Option<String>, String>
where
    Fut: std::future::Future<Output = Result<(), String>>,
{
    use crate::providers::openai_codex::OpenAICodexProvider;

    let _guard = OpenAICodexProvider::lock_refresh_guard().await?;
    let tokens = {
        let registry = gcx.providers.read().await;
        if expected_stamp.is_some_and(|stamp| !stamp.matches(&registry, provider_name)) {
            return Err("OpenAI Codex credential identity changed; retry the request".into());
        }
        registry
            .get(provider_name)
            .and_then(|provider| provider.as_any().downcast_ref::<OpenAICodexProvider>())
            .map(|provider| provider.oauth_tokens.clone())
    };
    let Some(tokens) = tokens else {
        if let Some(message) =
            OpenAICodexProvider::codex_cli_unmanaged_refresh_message(rejected_access_token)
        {
            return Err(message);
        }
        return Ok(None);
    };
    if !tokens.access_token.is_empty()
        && !tokens.is_expired()
        && (status.is_none() || tokens.access_token != rejected_access_token)
    {
        verify().await?;
        return Ok(Some(tokens.access_token));
    }
    if tokens.refresh_token.is_empty() {
        if let Some(message) =
            OpenAICodexProvider::codex_cli_unmanaged_refresh_message(rejected_access_token)
        {
            return Err(message);
        }
    }
    if !refresh_allowed(provider_name, &tokens.refresh_token, status) {
        return Ok(None);
    }

    verify().await?;
    if !current_refresh_stamp(gcx, provider_name, expected_stamp).await {
        return Err("OpenAI Codex credential identity changed; retry the request".into());
    }
    let config_dir = &gcx.config_dir;
    let refreshed = match refresh_codex_access_token(http_client, &tokens.refresh_token).await {
        Ok(refreshed) => refreshed,
        Err(error) if is_permanent_refresh_error(&error) => {
            if save_refreshed_tokens_checked(
                gcx,
                config_dir,
                provider_name,
                &tokens,
                "",
                "",
                0,
                &tokens.chatgpt_account_id,
                expected_stamp,
            )
            .await?
            {
                mark_invalid_refresh_token(provider_name, &tokens.refresh_token);
            }
            return Err(format!("OpenAI Codex OAuth refresh token is invalid. Please log in again in OpenAI Codex provider settings: {error}"));
        }
        Err(error) => {
            return Err(format!(
            "OpenAI Codex OAuth refresh failed after backend rejected the access token: {error}"
        ))
        }
    };
    let account_id = if refreshed.chatgpt_account_id.is_empty() {
        &tokens.chatgpt_account_id
    } else {
        &refreshed.chatgpt_account_id
    };
    if !save_refreshed_tokens_checked(
        gcx,
        config_dir,
        provider_name,
        &tokens,
        &refreshed.access_token,
        &refreshed.refresh_token,
        refreshed.expires_at,
        account_id,
        expected_stamp,
    )
    .await?
    {
        return Err("OpenAI Codex authentication changed during refresh; retry the request".into());
    }
    if (!current_refresh_stamp(gcx, provider_name, expected_stamp).await)
        || account_id != &tokens.chatgpt_account_id
    {
        return Err("OpenAI Codex account changed during refresh; retry the request".into());
    }
    Ok((!refreshed.access_token.is_empty()).then_some(refreshed.access_token))
}

async fn try_refresh_openai_codex_instances(
    gcx: &Arc<GlobalContext>,
    http_client: &reqwest::Client,
    config_dir: &std::path::Path,
) {
    let candidates = {
        let registry = gcx.providers.read().await;
        registry
            .iter()
            .filter(|(_, provider)| provider.base_provider_name() == "openai_codex")
            .filter_map(|(_, provider)| {
                let oauth_tokens = provider
                    .as_any()
                    .downcast_ref::<crate::providers::openai_codex::OpenAICodexProvider>()?
                    .oauth_tokens
                    .clone();
                Some(OAuthRefreshCandidate {
                    instance_id: provider.name().to_string(),
                    display_name: provider.display_name().to_string(),
                    oauth_tokens,
                })
            })
            .collect::<Vec<_>>()
    };

    for candidate in candidates {
        try_refresh_openai_codex(gcx, http_client, config_dir, candidate).await;
    }
}

async fn try_refresh_openai_codex(
    gcx: &Arc<GlobalContext>,
    http_client: &reqwest::Client,
    config_dir: &std::path::Path,
    candidate: OAuthRefreshCandidate<crate::providers::openai_codex_oauth::OAuthTokens>,
) {
    let instance_id = candidate.instance_id;
    let display_name = candidate.display_name;
    let candidate_tokens = candidate.oauth_tokens;

    if candidate_tokens.is_empty() || candidate_tokens.refresh_token.is_empty() {
        return;
    }

    if !needs_refresh(candidate_tokens.expires_at) {
        return;
    }

    if is_invalid_refresh_token(&instance_id, &candidate_tokens.refresh_token) {
        return;
    }

    let _guard =
        match crate::providers::openai_codex::OpenAICodexProvider::lock_refresh_guard().await {
            Ok(guard) => guard,
            Err(error) => {
                tracing::warn!(
                    "{}: failed to acquire OAuth refresh guard: {}",
                    display_name,
                    error
                );
                return;
            }
        };
    let Some(oauth_tokens) = ({
        let registry = gcx.providers.read().await;
        registry
            .get(&instance_id)
            .and_then(|provider| {
                provider
                    .as_any()
                    .downcast_ref::<crate::providers::openai_codex::OpenAICodexProvider>()
            })
            .map(|provider| provider.oauth_tokens.clone())
    }) else {
        return;
    };
    if oauth_tokens.is_empty()
        || oauth_tokens.refresh_token.is_empty()
        || !needs_refresh(oauth_tokens.expires_at)
        || is_invalid_refresh_token(&instance_id, &oauth_tokens.refresh_token)
    {
        return;
    }

    tracing::info!(
        "{}: refreshing OAuth token (expires_at={})",
        display_name,
        oauth_tokens.expires_at
    );

    match crate::providers::openai_codex_oauth::refresh_access_token(
        http_client,
        &oauth_tokens.refresh_token,
    )
    .await
    {
        Ok(new_tokens) => {
            tracing::info!("{}: OAuth token refreshed successfully", display_name);
            let saved = match save_refreshed_tokens(
                gcx,
                config_dir,
                &instance_id,
                &oauth_tokens,
                &new_tokens.access_token,
                &new_tokens.refresh_token,
                new_tokens.expires_at,
                if new_tokens.chatgpt_account_id.is_empty() {
                    &oauth_tokens.chatgpt_account_id
                } else {
                    &new_tokens.chatgpt_account_id
                },
            )
            .await
            {
                Ok(saved) => saved,
                Err(e) => {
                    tracing::warn!("{}: failed to save refreshed tokens: {}", display_name, e);
                    false
                }
            };
            if saved && clear_oauth_failure(&instance_id) {
                let ev = refact_buddy_core::types::make_runtime_event(
                    "connection_restored",
                    &format!("{}: OAuth token refreshed", display_name),
                    "provider",
                    &format!("oauth_{}", instance_id),
                    "completed",
                    None,
                );
                crate::app_state::AppState::from_gcx((*gcx).clone())
                    .await
                    .buddy_event_sink
                    .enqueue_event_unattributed(ev)
                    .await;
            }
        }
        Err(e) => {
            let first_failure = mark_oauth_failure(&instance_id);
            if is_permanent_refresh_error(&e) {
                mark_invalid_refresh_token(&instance_id, &oauth_tokens.refresh_token);
                if first_failure {
                    tracing::warn!(
                        "{}: OAuth refresh token is invalid; clearing saved refresh token. Please log in again if Codex stops working: {}",
                        display_name,
                        e
                    );
                } else {
                    tracing::debug!(
                        "{}: OAuth refresh token is still invalid: {}",
                        display_name,
                        e
                    );
                }
                let cleared = match save_refreshed_tokens(
                    gcx,
                    config_dir,
                    &instance_id,
                    &oauth_tokens,
                    "",
                    "",
                    0,
                    &oauth_tokens.chatgpt_account_id,
                )
                .await
                {
                    Ok(cleared) => cleared,
                    Err(save_err) => {
                        tracing::warn!(
                            "{}: failed to clear invalid OAuth refresh token: {}",
                            display_name,
                            save_err
                        );
                        false
                    }
                };
                if first_failure && cleared {
                    let ev = refact_buddy_core::types::make_runtime_event(
                        "connection_lost",
                        &format!(
                            "{} OAuth expired — please log in again if needed",
                            display_name
                        ),
                        "provider",
                        &format!("oauth_{}", instance_id),
                        "failed",
                        Some("high"),
                    );
                    crate::app_state::AppState::from_gcx((*gcx).clone())
                        .await
                        .buddy_event_sink
                        .enqueue_event_unattributed(ev)
                        .await;
                }
                return;
            }
            if first_failure {
                tracing::warn!("{}: OAuth token refresh failed: {}", display_name, e);
                let ev = refact_buddy_core::types::make_runtime_event(
                    "connection_lost",
                    &format!("{}: OAuth refresh failed", display_name),
                    "provider",
                    &format!("oauth_{}", instance_id),
                    "failed",
                    Some("high"),
                );
                crate::app_state::AppState::from_gcx((*gcx).clone())
                    .await
                    .buddy_event_sink
                    .enqueue_event_unattributed(ev)
                    .await;
            } else {
                tracing::debug!("{}: OAuth token refresh still failing: {}", display_name, e);
            }
        }
    }
}

async fn try_refresh_xai_oauth_instances(
    gcx: &Arc<GlobalContext>,
    http_client: &reqwest::Client,
    config_dir: &std::path::Path,
) {
    let candidates = {
        let registry = gcx.providers.read().await;
        registry
            .iter()
            .filter(|(_, provider)| provider.base_provider_name() == "xai_oauth")
            .filter_map(|(_, provider)| {
                let oauth_tokens = provider
                    .as_any()
                    .downcast_ref::<crate::providers::xai_oauth::XAIOAuthProvider>()?
                    .oauth_tokens
                    .clone();
                Some(OAuthRefreshCandidate {
                    instance_id: provider.name().to_string(),
                    display_name: provider.display_name().to_string(),
                    oauth_tokens,
                })
            })
            .collect::<Vec<_>>()
    };

    for candidate in candidates {
        try_refresh_xai_oauth(gcx, http_client, config_dir, candidate).await;
    }
}

async fn try_refresh_xai_oauth(
    gcx: &Arc<GlobalContext>,
    http_client: &reqwest::Client,
    config_dir: &std::path::Path,
    candidate: OAuthRefreshCandidate<crate::providers::xai_oauth_flow::OAuthTokens>,
) {
    let instance_id = candidate.instance_id;
    let display_name = candidate.display_name;
    let candidate_tokens = candidate.oauth_tokens;

    if candidate_tokens.is_empty() || candidate_tokens.refresh_token.is_empty() {
        return;
    }

    if !needs_refresh(candidate_tokens.expires_at) {
        return;
    }

    if is_invalid_refresh_token(&instance_id, &candidate_tokens.refresh_token) {
        return;
    }

    let _guard = match crate::providers::xai_oauth::XAIOAuthProvider::lock_refresh_guard().await {
        Ok(guard) => guard,
        Err(error) => {
            tracing::warn!(
                "{}: failed to acquire OAuth refresh guard: {}",
                display_name,
                error
            );
            return;
        }
    };
    let Some(oauth_tokens) = ({
        let registry = gcx.providers.read().await;
        registry
            .get(&instance_id)
            .and_then(|provider| {
                provider
                    .as_any()
                    .downcast_ref::<crate::providers::xai_oauth::XAIOAuthProvider>()
            })
            .map(|provider| provider.oauth_tokens.clone())
    }) else {
        return;
    };
    if oauth_tokens.is_empty()
        || oauth_tokens.refresh_token.is_empty()
        || !needs_refresh(oauth_tokens.expires_at)
        || is_invalid_refresh_token(&instance_id, &oauth_tokens.refresh_token)
    {
        return;
    }

    tracing::info!(
        "{}: refreshing OAuth token (expires_at={})",
        display_name,
        oauth_tokens.expires_at
    );

    match crate::providers::xai_oauth_flow::refresh_access_token(
        http_client,
        &oauth_tokens.refresh_token,
    )
    .await
    {
        Ok(new_tokens) => {
            tracing::info!("{}: OAuth token refreshed successfully", display_name);
            let saved = match save_xai_refreshed_tokens(
                gcx,
                config_dir,
                &instance_id,
                &oauth_tokens,
                &new_tokens.access_token,
                &new_tokens.refresh_token,
                new_tokens.expires_at,
            )
            .await
            {
                Ok(saved) => saved,
                Err(e) => {
                    tracing::warn!("{}: failed to save refreshed tokens: {}", display_name, e);
                    false
                }
            };
            if saved && clear_oauth_failure(&instance_id) {
                let ev = refact_buddy_core::types::make_runtime_event(
                    "connection_restored",
                    &format!("{}: OAuth token refreshed", display_name),
                    "provider",
                    &format!("oauth_{}", instance_id),
                    "completed",
                    None,
                );
                crate::app_state::AppState::from_gcx((*gcx).clone())
                    .await
                    .buddy_event_sink
                    .enqueue_event_unattributed(ev)
                    .await;
            }
        }
        Err(e) => {
            let first_failure = mark_oauth_failure(&instance_id);
            if is_permanent_refresh_error(&e) {
                mark_invalid_refresh_token(&instance_id, &oauth_tokens.refresh_token);
                if first_failure {
                    tracing::warn!(
                        "{}: OAuth refresh token is invalid; clearing saved refresh token. Please log in again if Grok stops working: {}",
                        display_name,
                        e
                    );
                } else {
                    tracing::debug!(
                        "{}: OAuth refresh token is still invalid: {}",
                        display_name,
                        e
                    );
                }
                let cleared = match save_xai_refreshed_tokens(
                    gcx,
                    config_dir,
                    &instance_id,
                    &oauth_tokens,
                    "",
                    "",
                    0,
                )
                .await
                {
                    Ok(cleared) => cleared,
                    Err(save_err) => {
                        tracing::warn!(
                            "{}: failed to clear invalid OAuth refresh token: {}",
                            display_name,
                            save_err
                        );
                        false
                    }
                };
                if first_failure && cleared {
                    let ev = refact_buddy_core::types::make_runtime_event(
                        "connection_lost",
                        &format!(
                            "{} OAuth expired — please log in again if needed",
                            display_name
                        ),
                        "provider",
                        &format!("oauth_{}", instance_id),
                        "failed",
                        Some("high"),
                    );
                    crate::app_state::AppState::from_gcx((*gcx).clone())
                        .await
                        .buddy_event_sink
                        .enqueue_event_unattributed(ev)
                        .await;
                }
                return;
            }
            if first_failure {
                tracing::warn!("{}: OAuth token refresh failed: {}", display_name, e);
                let ev = refact_buddy_core::types::make_runtime_event(
                    "connection_lost",
                    &format!("{}: OAuth refresh failed", display_name),
                    "provider",
                    &format!("oauth_{}", instance_id),
                    "failed",
                    Some("high"),
                );
                crate::app_state::AppState::from_gcx((*gcx).clone())
                    .await
                    .buddy_event_sink
                    .enqueue_event_unattributed(ev)
                    .await;
            } else {
                tracing::debug!("{}: OAuth token refresh still failing: {}", display_name, e);
            }
        }
    }
}

async fn try_refresh_google_antigravity_instances(
    gcx: &Arc<GlobalContext>,
    http_client: &reqwest::Client,
    config_dir: &std::path::Path,
) {
    let candidates = {
        let registry = gcx.providers.read().await;
        registry
            .iter()
            .filter(|(_, provider)| provider.base_provider_name() == "google_antigravity")
            .filter_map(|(_, provider)| {
                let oauth_tokens = provider
                    .as_any()
                    .downcast_ref::<
                        crate::providers::google_antigravity::GoogleAntigravityProvider,
                    >()?
                    .oauth_tokens
                    .clone();
                Some(OAuthRefreshCandidate {
                    instance_id: provider.name().to_string(),
                    display_name: provider.display_name().to_string(),
                    oauth_tokens,
                })
            })
            .collect::<Vec<_>>()
    };

    for candidate in candidates {
        try_refresh_google_antigravity(gcx, http_client, config_dir, candidate).await;
    }
}

async fn try_refresh_google_antigravity(
    gcx: &Arc<GlobalContext>,
    http_client: &reqwest::Client,
    config_dir: &std::path::Path,
    candidate: OAuthRefreshCandidate<crate::providers::google_antigravity_oauth::OAuthTokens>,
) {
    use crate::providers::google_antigravity::GoogleAntigravityProvider;

    let instance_id = candidate.instance_id;
    let display_name = candidate.display_name;
    let candidate_tokens = candidate.oauth_tokens;

    if candidate_tokens.is_empty() || candidate_tokens.refresh_token.is_empty() {
        return;
    }

    if !needs_refresh(candidate_tokens.expires_at) {
        return;
    }

    if is_invalid_refresh_token(&instance_id, &candidate_tokens.refresh_token) {
        return;
    }

    let _guard = match GoogleAntigravityProvider::lock_refresh_guard().await {
        Ok(guard) => guard,
        Err(error) => {
            tracing::warn!(
                "{}: failed to acquire OAuth refresh guard: {}",
                display_name,
                error
            );
            return;
        }
    };
    let Some(oauth_tokens) = ({
        let registry = gcx.providers.read().await;
        registry
            .get(&instance_id)
            .and_then(|provider| {
                provider.as_any().downcast_ref::<
                    crate::providers::google_antigravity::GoogleAntigravityProvider,
                >()
            })
            .map(|provider| provider.oauth_tokens.clone())
    }) else {
        return;
    };
    if oauth_tokens.is_empty()
        || oauth_tokens.refresh_token.is_empty()
        || !needs_refresh(oauth_tokens.expires_at)
        || is_invalid_refresh_token(&instance_id, &oauth_tokens.refresh_token)
    {
        return;
    }

    tracing::info!(
        "{}: refreshing OAuth token (expires_at={})",
        display_name,
        oauth_tokens.expires_at
    );

    match crate::providers::google_antigravity_oauth::refresh_access_token(
        http_client,
        &oauth_tokens.refresh_token,
    )
    .await
    {
        Ok(new_tokens) => {
            tracing::info!("{}: OAuth token refreshed successfully", display_name);
            let project_id = if new_tokens.project_id.is_empty() {
                &oauth_tokens.project_id
            } else {
                &new_tokens.project_id
            };
            let saved = match save_google_antigravity_refreshed_tokens(
                gcx,
                config_dir,
                &instance_id,
                &oauth_tokens,
                &new_tokens.access_token,
                &new_tokens.refresh_token,
                new_tokens.expires_at,
                project_id,
            )
            .await
            {
                Ok(saved) => saved,
                Err(e) => {
                    tracing::warn!("{}: failed to save refreshed tokens: {}", display_name, e);
                    false
                }
            };
            if saved && clear_oauth_failure(&instance_id) {
                let ev = refact_buddy_core::types::make_runtime_event(
                    "connection_restored",
                    &format!("{}: OAuth token refreshed", display_name),
                    "provider",
                    &format!("oauth_{}", instance_id),
                    "completed",
                    None,
                );
                crate::app_state::AppState::from_gcx((*gcx).clone())
                    .await
                    .buddy_event_sink
                    .enqueue_event_unattributed(ev)
                    .await;
            }
        }
        Err(e) => {
            let first_failure = mark_oauth_failure(&instance_id);
            if is_permanent_refresh_error(&e) {
                mark_invalid_refresh_token(&instance_id, &oauth_tokens.refresh_token);
                if first_failure {
                    tracing::warn!(
                        concat!(
                            "{}: OAuth refresh token is invalid; clearing saved refresh token. ",
                            "Please log in again if Google Antigravity stops working: {}"
                        ),
                        display_name,
                        e
                    );
                } else {
                    tracing::debug!(
                        "{}: OAuth refresh token is still invalid: {}",
                        display_name,
                        e
                    );
                }
                let cleared = match save_google_antigravity_refreshed_tokens(
                    gcx,
                    config_dir,
                    &instance_id,
                    &oauth_tokens,
                    "",
                    "",
                    0,
                    &oauth_tokens.project_id,
                )
                .await
                {
                    Ok(cleared) => cleared,
                    Err(save_err) => {
                        tracing::warn!(
                            "{}: failed to clear invalid OAuth refresh token: {}",
                            display_name,
                            save_err
                        );
                        false
                    }
                };
                if first_failure && cleared {
                    let ev = refact_buddy_core::types::make_runtime_event(
                        "connection_lost",
                        &format!(
                            "{} OAuth expired — please log in again if needed",
                            display_name
                        ),
                        "provider",
                        &format!("oauth_{}", instance_id),
                        "failed",
                        Some("high"),
                    );
                    crate::app_state::AppState::from_gcx((*gcx).clone())
                        .await
                        .buddy_event_sink
                        .enqueue_event_unattributed(ev)
                        .await;
                }
                return;
            }
            if first_failure {
                tracing::warn!("{}: OAuth token refresh failed: {}", display_name, e);
                let ev = refact_buddy_core::types::make_runtime_event(
                    "connection_lost",
                    &format!("{}: OAuth refresh failed", display_name),
                    "provider",
                    &format!("oauth_{}", instance_id),
                    "failed",
                    Some("high"),
                );
                crate::app_state::AppState::from_gcx((*gcx).clone())
                    .await
                    .buddy_event_sink
                    .enqueue_event_unattributed(ev)
                    .await;
            } else {
                tracing::debug!("{}: OAuth token refresh still failing: {}", display_name, e);
            }
        }
    }
}

async fn save_google_antigravity_refreshed_tokens(
    gcx: &Arc<GlobalContext>,
    config_dir: &std::path::Path,
    provider_name: &str,
    expected_tokens: &crate::providers::google_antigravity_oauth::OAuthTokens,
    access_token: &str,
    refresh_token: &str,
    expires_at: i64,
    project_id: &str,
) -> Result<bool, String> {
    save_google_antigravity_refreshed_tokens_checked(
        gcx,
        config_dir,
        provider_name,
        expected_tokens,
        access_token,
        refresh_token,
        expires_at,
        project_id,
        None,
    )
    .await
}

pub(super) async fn refresh_antigravity_quota_tokens(
    gcx: &Arc<GlobalContext>,
    id: &str,
    expected_epoch: Option<u64>,
    rejected: &crate::providers::google_antigravity_oauth::OAuthTokens,
) -> Result<crate::providers::google_antigravity_oauth::OAuthTokens, String> {
    use crate::providers::google_antigravity::GoogleAntigravityProvider;
    let stamp = expected_epoch.map(|epoch| RefreshStamp {
        epoch,
        structural_revision: None,
    });
    let _guard = GoogleAntigravityProvider::lock_refresh_guard().await?;
    let current = {
        let registry = gcx.providers.read().await;
        registry
            .get(id)
            .and_then(|entry| entry.as_any().downcast_ref::<GoogleAntigravityProvider>())
            .filter(|_| stamp.is_none_or(|stamp| stamp.matches(&registry, id)))
            .map(|provider| provider.oauth_tokens.clone())
    }
    .ok_or("Google Antigravity credentials changed; refresh quota again")?;
    if current != *rejected {
        if stamp.is_some()
            && current.project_id == rejected.project_id
            && current.access_token != rejected.access_token
            && !current.access_token.is_empty()
            && current.expires_at > chrono::Utc::now().timestamp_millis()
        {
            return Ok(current);
        }
        return Err("Google Antigravity credentials changed; refresh quota again".into());
    }
    let mut refreshed =
        refresh_antigravity_access_token(&gcx.http_client, &current.refresh_token).await?;
    if refreshed.project_id.is_empty() {
        refreshed.project_id.clone_from(&current.project_id);
    }
    if !save_google_antigravity_refreshed_tokens_checked(
        gcx,
        &gcx.config_dir,
        id,
        &current,
        &refreshed.access_token,
        &refreshed.refresh_token,
        refreshed.expires_at,
        &refreshed.project_id,
        stamp,
    )
    .await?
    {
        return Err("Google Antigravity credentials changed; refresh quota again".into());
    }
    Ok(refreshed)
}

async fn save_google_antigravity_refreshed_tokens_checked(
    gcx: &Arc<GlobalContext>,
    config_dir: &std::path::Path,
    provider_name: &str,
    expected_tokens: &crate::providers::google_antigravity_oauth::OAuthTokens,
    access_token: &str,
    refresh_token: &str,
    expires_at: i64,
    project_id: &str,
    expected_stamp: Option<RefreshStamp>,
) -> Result<bool, String> {
    commit_oauth_refresh(
        gcx,
        config_dir,
        provider_name,
        expected_stamp,
        !expected_tokens.access_token.is_empty()
            && !access_token.is_empty()
            && expected_tokens.project_id == project_id,
        expected_tokens.expires_at <= chrono::Utc::now().timestamp_millis()
            && !access_token.is_empty()
            && expires_at > chrono::Utc::now().timestamp_millis(),
        |registry| {
            registry
                .get(provider_name)
                .and_then(|provider| {
                    provider.as_any().downcast_ref::<
                        crate::providers::google_antigravity::GoogleAntigravityProvider,
                    >()
                })
                .is_some_and(|provider| &provider.oauth_tokens == expected_tokens)
        },
        |value| {
            let identity =
                crate::providers::identity::provider_identity_from_yaml(provider_name, &value)?;
            if identity.base_provider != "google_antigravity" {
                return Ok(None);
            }
            let mut yaml_map = value.as_mapping().cloned().ok_or_else(|| {
                "Config file root is not a YAML mapping. Cannot safely patch.".to_string()
            })?;

            let mut tokens_map = yaml_map
                .get(&serde_yaml::Value::String("oauth_tokens".to_string()))
                .and_then(|v| v.as_mapping())
                .cloned()
                .unwrap_or_default();
            let current_tokens: crate::providers::google_antigravity_oauth::OAuthTokens =
                serde_yaml::from_value(serde_yaml::Value::Mapping(tokens_map.clone()))
                    .map_err(|error| format!("Failed to parse existing OAuth tokens: {}", error))?;
            if &current_tokens != expected_tokens {
                return Ok(None);
            }

            tokens_map.insert(
                serde_yaml::Value::String("access_token".to_string()),
                serde_yaml::Value::String(access_token.to_string()),
            );
            tokens_map.insert(
                serde_yaml::Value::String("refresh_token".to_string()),
                serde_yaml::Value::String(refresh_token.to_string()),
            );
            tokens_map.insert(
                serde_yaml::Value::String("expires_at".to_string()),
                serde_yaml::Value::Number(serde_yaml::Number::from(expires_at)),
            );
            tokens_map.insert(
                serde_yaml::Value::String("project_id".to_string()),
                serde_yaml::Value::String(project_id.to_string()),
            );

            yaml_map.insert(
                serde_yaml::Value::String("oauth_tokens".to_string()),
                serde_yaml::Value::Mapping(tokens_map),
            );

            Ok(Some(serde_yaml::Value::Mapping(yaml_map)))
        },
        |registry, same_identity| {
            let Some(mut entry) = registry.get_mut_for_oauth_rotation(provider_name, same_identity)
            else {
                return false;
            };
            entry
                .as_any_mut()
                .downcast_mut::<crate::providers::google_antigravity::GoogleAntigravityProvider>()
                .filter(|provider| &provider.oauth_tokens == expected_tokens)
                .map(|provider| {
                    provider.apply_oauth_refresh_tokens(access_token, refresh_token, expires_at);
                    provider.oauth_tokens.project_id = project_id.to_string();
                })
                .is_some()
        },
    )
    .await
}

async fn save_xai_refreshed_tokens(
    gcx: &Arc<GlobalContext>,
    config_dir: &std::path::Path,
    provider_name: &str,
    expected_tokens: &crate::providers::xai_oauth_flow::OAuthTokens,
    access_token: &str,
    refresh_token: &str,
    expires_at: i64,
) -> Result<bool, String> {
    save_xai_refreshed_tokens_checked(
        gcx,
        config_dir,
        provider_name,
        expected_tokens,
        access_token,
        refresh_token,
        expires_at,
        None,
    )
    .await
}

async fn save_xai_refreshed_tokens_checked(
    gcx: &Arc<GlobalContext>,
    config_dir: &std::path::Path,
    provider_name: &str,
    expected_tokens: &crate::providers::xai_oauth_flow::OAuthTokens,
    access_token: &str,
    refresh_token: &str,
    expires_at: i64,
    expected_stamp: Option<RefreshStamp>,
) -> Result<bool, String> {
    commit_oauth_refresh(
        gcx,
        config_dir,
        provider_name,
        expected_stamp,
        !expected_tokens.access_token.is_empty() && !access_token.is_empty(),
        false,
        |registry| {
            registry
                .get(provider_name)
                .and_then(|provider| {
                    provider
                        .as_any()
                        .downcast_ref::<crate::providers::xai_oauth::XAIOAuthProvider>()
                })
                .is_some_and(|provider| &provider.oauth_tokens == expected_tokens)
        },
        |value| {
            let identity =
                crate::providers::identity::provider_identity_from_yaml(provider_name, &value)?;
            if identity.base_provider != "xai_oauth" {
                return Ok(None);
            }
            let mut yaml_map = value.as_mapping().cloned().ok_or_else(|| {
                "Config file root is not a YAML mapping. Cannot safely patch.".to_string()
            })?;

            let mut tokens_map = yaml_map
                .get(&serde_yaml::Value::String("oauth_tokens".to_string()))
                .and_then(|v| v.as_mapping())
                .cloned()
                .unwrap_or_default();
            let current_tokens: crate::providers::xai_oauth_flow::OAuthTokens =
                serde_yaml::from_value(serde_yaml::Value::Mapping(tokens_map.clone()))
                    .map_err(|error| format!("Failed to parse existing OAuth tokens: {}", error))?;
            if &current_tokens != expected_tokens {
                return Ok(None);
            }

            tokens_map.insert(
                serde_yaml::Value::String("access_token".to_string()),
                serde_yaml::Value::String(access_token.to_string()),
            );
            tokens_map.insert(
                serde_yaml::Value::String("refresh_token".to_string()),
                serde_yaml::Value::String(refresh_token.to_string()),
            );
            tokens_map.insert(
                serde_yaml::Value::String("expires_at".to_string()),
                serde_yaml::Value::Number(serde_yaml::Number::from(expires_at)),
            );

            yaml_map.insert(
                serde_yaml::Value::String("oauth_tokens".to_string()),
                serde_yaml::Value::Mapping(tokens_map),
            );

            Ok(Some(serde_yaml::Value::Mapping(yaml_map)))
        },
        |registry, same_identity| {
            let Some(mut entry) = registry.get_mut_for_oauth_rotation(provider_name, same_identity)
            else {
                return false;
            };
            entry
                .as_any_mut()
                .downcast_mut::<crate::providers::xai_oauth::XAIOAuthProvider>()
                .filter(|provider| &provider.oauth_tokens == expected_tokens)
                .map(|provider| {
                    provider.apply_oauth_refresh_tokens(access_token, refresh_token, expires_at);
                })
                .is_some()
        },
    )
    .await
}

fn needs_refresh(expires_at: i64) -> bool {
    if expires_at == 0 {
        return true;
    }
    let now_ms = chrono::Utc::now().timestamp_millis();
    now_ms >= expires_at.saturating_sub(REFRESH_BEFORE_EXPIRY_MS)
}

pub(crate) async fn save_refreshed_tokens(
    gcx: &Arc<GlobalContext>,
    config_dir: &std::path::Path,
    provider_name: &str,
    expected_tokens: &crate::providers::openai_codex_oauth::OAuthTokens,
    access_token: &str,
    refresh_token: &str,
    expires_at: i64,
    account_id: &str,
) -> Result<bool, String> {
    save_refreshed_tokens_checked(
        gcx,
        config_dir,
        provider_name,
        expected_tokens,
        access_token,
        refresh_token,
        expires_at,
        account_id,
        None,
    )
    .await
}

async fn save_refreshed_tokens_checked(
    gcx: &Arc<GlobalContext>,
    config_dir: &std::path::Path,
    provider_name: &str,
    expected_tokens: &crate::providers::openai_codex_oauth::OAuthTokens,
    access_token: &str,
    refresh_token: &str,
    expires_at: i64,
    account_id: &str,
    expected_stamp: Option<RefreshStamp>,
) -> Result<bool, String> {
    commit_oauth_refresh(
        gcx,
        config_dir,
        provider_name,
        expected_stamp,
        !expected_tokens.access_token.is_empty()
            && !access_token.is_empty()
            && expected_tokens.chatgpt_account_id == account_id,
        expected_tokens.is_expired() && expires_at > chrono::Utc::now().timestamp_millis(),
        |registry| {
            registry
                .get(provider_name)
                .and_then(|provider| {
                    provider
                        .as_any()
                        .downcast_ref::<crate::providers::openai_codex::OpenAICodexProvider>()
                })
                .is_some_and(|provider| &provider.oauth_tokens == expected_tokens)
        },
        |value| {
            let identity =
                crate::providers::identity::provider_identity_from_yaml(provider_name, &value)?;
            if identity.base_provider != "openai_codex" {
                return Ok(None);
            }
            let mut yaml_map = value.as_mapping().cloned().ok_or_else(|| {
                "Config file root is not a YAML mapping. Cannot safely patch.".to_string()
            })?;

            let mut tokens_map = yaml_map
                .get(&serde_yaml::Value::String("oauth_tokens".to_string()))
                .and_then(|v| v.as_mapping())
                .cloned()
                .unwrap_or_default();
            let current_tokens: crate::providers::openai_codex_oauth::OAuthTokens =
                serde_yaml::from_value(serde_yaml::Value::Mapping(tokens_map.clone()))
                    .map_err(|error| format!("Failed to parse existing OAuth tokens: {}", error))?;
            if &current_tokens != expected_tokens {
                return Ok(None);
            }

            tokens_map.insert(
                serde_yaml::Value::String("access_token".to_string()),
                serde_yaml::Value::String(access_token.to_string()),
            );
            tokens_map.insert(
                serde_yaml::Value::String("refresh_token".to_string()),
                serde_yaml::Value::String(refresh_token.to_string()),
            );
            tokens_map.insert(
                serde_yaml::Value::String("expires_at".to_string()),
                serde_yaml::Value::Number(serde_yaml::Number::from(expires_at)),
            );

            tokens_map.insert(
                serde_yaml::Value::String("chatgpt_account_id".to_string()),
                serde_yaml::Value::String(account_id.to_string()),
            );

            yaml_map.insert(
                serde_yaml::Value::String("oauth_tokens".to_string()),
                serde_yaml::Value::Mapping(tokens_map),
            );

            Ok(Some(serde_yaml::Value::Mapping(yaml_map)))
        },
        |registry, same_identity| {
            let Some(mut entry) = registry.get_mut_for_oauth_rotation(provider_name, same_identity)
            else {
                return false;
            };
            entry
                .as_any_mut()
                .downcast_mut::<crate::providers::openai_codex::OpenAICodexProvider>()
                .filter(|provider| &provider.oauth_tokens == expected_tokens)
                .map(|provider| {
                    provider.apply_oauth_refresh_tokens(access_token, refresh_token, expires_at);
                    provider.oauth_tokens.chatgpt_account_id = account_id.to_string();
                })
                .is_some()
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn usable_oauth_preparation_and_receipt_do_not_wait_for_registry_writer() {
        use super::*;
        use crate::providers::openai_codex::OpenAICodexProvider;
        use futures::FutureExt;

        let gcx = crate::global_context::tests::make_test_gcx().await;
        let id = "openai_codex";
        let mut registry = gcx.providers.write().await;
        let mut provider = OpenAICodexProvider::default();
        provider.oauth_tokens.access_token = "committed-fixture".into();
        provider.oauth_tokens.expires_at = i64::MAX;
        registry.add(Box::new(provider));
        let epoch = registry.auth_epoch(id).unwrap();
        let structural_revision = registry.instance_caps_revision(id).unwrap();
        let model = BaseModelRecord {
            id: format!("{id}/fixture"),
            api_key: "stale-caps-fixture".into(),
            provider_caps_revision: Some(structural_revision),
            extra_headers: [(OAUTH_AUTH_EPOCH_HEADER.into(), epoch.to_string())].into(),
            ..Default::default()
        };
        let prepare = || {
            prepare_oauth_dispatch_receipt(&gcx, &model)
                .now_or_never()
                .expect("usable credentials must not wait for the registry writer")
        };

        let first = prepare().unwrap().unwrap();
        assert_eq!(first.model.api_key, "committed-fixture");
        assert_eq!(first.instance_revision, registry.instance_revisions()[id]);
        assert_eq!(first.auth_epoch, epoch);
        assert_eq!(first.structural_revision, structural_revision);
        assert!(first.ensure_current(&gcx).now_or_never().unwrap().is_ok());

        {
            let mut edit = registry.get_mut_for_oauth_rotation(id, true).unwrap();
            edit.as_any_mut()
                .downcast_mut::<OpenAICodexProvider>()
                .unwrap()
                .oauth_tokens
                .access_token = "rotated-fixture".into();
            let during = prepare().unwrap().unwrap();
            assert_eq!(during.model.api_key, "committed-fixture");
            assert_eq!(during.instance_revision, first.instance_revision);
        }

        let mut rotated = prepare().unwrap().unwrap();
        assert_eq!(rotated.model.api_key, "rotated-fixture");
        assert_eq!(rotated.instance_revision, registry.instance_revisions()[id]);
        assert_ne!(rotated.instance_revision, first.instance_revision);
        assert_eq!(rotated.auth_epoch, epoch);
        assert_eq!(rotated.structural_revision, structural_revision);
        assert!(first.ensure_current(&gcx).now_or_never().unwrap().is_err());
        assert!(rotated.ensure_current(&gcx).now_or_never().unwrap().is_ok());

        rotated.expires_at = 1;
        assert!(rotated
            .ensure_current(&gcx)
            .now_or_never()
            .unwrap()
            .is_err());
        let current = prepare().unwrap().unwrap();
        registry
            .get_mut(id)
            .unwrap()
            .set_model_enabled("fixture", false);
        assert_eq!(registry.auth_epoch(id), Some(epoch));
        assert!(current
            .ensure_current(&gcx)
            .now_or_never()
            .unwrap()
            .is_err());
        assert!(
            prepare().is_err(),
            "old model pins the previous destination"
        );

        let mut updated_model = model.clone();
        updated_model.provider_caps_revision = registry.instance_caps_revision(id);
        let current = prepare_oauth_dispatch_receipt(&gcx, &updated_model)
            .now_or_never()
            .unwrap()
            .unwrap()
            .unwrap();
        {
            let mut edit = registry.get_mut_for_oauth_rotation(id, false).unwrap();
            edit.as_any_mut()
                .downcast_mut::<OpenAICodexProvider>()
                .unwrap()
                .oauth_tokens
                .access_token = "different-identity-fixture".into();
        }
        assert_ne!(registry.auth_epoch(id), Some(epoch));
        assert!(current
            .ensure_current(&gcx)
            .now_or_never()
            .unwrap()
            .is_err());
        updated_model.provider_caps_revision = registry.instance_caps_revision(id);
        assert!(
            prepare_oauth_dispatch_receipt(&gcx, &updated_model)
                .now_or_never()
                .unwrap()
                .is_err(),
            "stale authority cannot use the replacement bearer"
        );
    }

    #[test]
    fn oauth_refresh_deadline_uses_earliest_eligible_expiry() {
        use super::*;
        use std::time::Duration;
        let now = 1_000_000;
        let future = now + REFRESH_BEFORE_EXPIRY_MS + 7_000;
        assert_eq!(
            next_oauth_refresh_delay(std::iter::empty(), now, false),
            None
        );
        assert_eq!(
            next_oauth_refresh_delay([future + 4_000, future].into_iter(), now, false),
            Some(Duration::from_secs(7))
        );
        assert_eq!(
            next_oauth_refresh_delay([0, future].into_iter(), now, false),
            Some(Duration::ZERO)
        );
        assert_eq!(
            next_oauth_refresh_delay([0, future].into_iter(), now, true),
            Some(Duration::from_secs(7))
        );
        assert_eq!(
            next_oauth_refresh_delay([0].into_iter(), now, true),
            Some(REFRESH_RETRY_DELAY)
        );
    }

    #[tokio::test]
    async fn xai_and_antigravity_each_refresh_once_after_401() {
        use super::*;
        use axum::{
            extract::State,
            http::{HeaderMap, StatusCode},
            routing::post,
            Json, Router,
        };
        use std::collections::BTreeMap;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let attempts = Arc::new(AtomicUsize::new(0));
        let refreshes = Arc::new(AtomicUsize::new(0));
        let router = Router::new()
            .route("/send", post(|State((attempts, _)): State<(Arc<AtomicUsize>, Arc<AtomicUsize>)>, headers: HeaderMap| async move {
                attempts.fetch_add(1, Ordering::SeqCst);
                if headers.get("authorization").and_then(|header| header.to_str().ok()) == Some("Bearer rotated-access") {
                    StatusCode::OK
                } else {
                    StatusCode::UNAUTHORIZED
                }
            }))
            .route("/refresh", post(|State((_, refreshes)): State<(Arc<AtomicUsize>, Arc<AtomicUsize>)>| async move {
                refreshes.fetch_add(1, Ordering::SeqCst);
                Json(serde_json::json!({"access_token": "rotated-access", "refresh_token": "rotated-refresh", "expires_in": 3600}))
            }))
            .with_state((attempts.clone(), refreshes.clone()));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(
            axum::Server::from_tcp(listener)
                .unwrap()
                .serve(router.into_make_service()),
        );
        for (index, base) in ["xai_oauth", "google_antigravity"].into_iter().enumerate() {
            let yaml = serde_yaml::from_str(&format!("enabled: true\noauth_tokens:\n  access_token: rejected-access\n  refresh_token: initial-refresh\n  expires_at: {}\n  project_id: same-project\n", i64::MAX)).unwrap();
            config_store::write_provider_config(&gcx.config_dir, base, yaml)
                .await
                .unwrap();
            let config = tokio::fs::read_to_string(config_store::provider_config_path(
                &gcx.config_dir,
                base,
            ))
            .await
            .unwrap();
            let epoch = {
                let mut registry = gcx.providers.write().await;
                let rev = registry.revision();
                let instances = registry.instance_revisions().clone();
                let observed = refact_providers::local_provider_config(
                    BTreeMap::from([(format!("{base}.yaml"), Ok(config))]),
                    &[],
                );
                assert_eq!(
                    registry.reconcile_disk(observed, rev, &instances),
                    Some(true)
                );
                registry.auth_epoch(base).unwrap()
            };
            let input = BaseModelRecord {
                id: format!("{base}/model"),
                extra_headers: [(OAUTH_AUTH_EPOCH_HEADER.into(), epoch.to_string())].into(),
                ..Default::default()
            };
            let request = prepare_oauth_dispatch_receipt(&gcx, &input)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(refreshes.load(Ordering::SeqCst), index);
            let bearer = |model: &BaseModelRecord| {
                if base == "xai_oauth" {
                    model.api_key.clone()
                } else {
                    model.auth_token.clone()
                }
            };
            let status = gcx
                .http_client
                .post(format!("{url}/send"))
                .bearer_auth(bearer(&request.model))
                .send()
                .await
                .unwrap()
                .status();
            assert_eq!(status, reqwest::StatusCode::UNAUTHORIZED);
            let renewed = with_oauth_refresh_url_for_test(
                format!("{url}/refresh"),
                refresh_oauth_model_for_retry(&gcx, &request.model, status),
            )
            .await
            .unwrap()
            .unwrap();
            renewed.ensure_current(&gcx).await.unwrap();
            assert_eq!(renewed.auth_epoch, epoch);
            let status = gcx
                .http_client
                .post(format!("{url}/send"))
                .bearer_auth(bearer(&renewed.model))
                .send()
                .await
                .unwrap()
                .status();
            assert_eq!(status, reqwest::StatusCode::OK);
            assert_eq!(attempts.load(Ordering::SeqCst), (index + 1) * 2);
            assert_eq!(refreshes.load(Ordering::SeqCst), index + 1);

            gcx.providers
                .write()
                .await
                .get_mut(base)
                .unwrap()
                .set_model_enabled("model", false);
            assert!(renewed.ensure_current(&gcx).await.is_err());
            assert!(refresh_oauth_model_for_retry(
                &gcx,
                &renewed.model,
                reqwest::StatusCode::UNAUTHORIZED
            )
            .await
            .is_err());
        }
        server.abort();
        let _ = server.await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unrelated_oauth_resolution_continues_during_file_transaction() {
        use super::*;
        let gcx = crate::global_context::tests::make_test_gcx().await;
        config_store::write_provider_config(
            &gcx.config_dir,
            "openai_codex",
            serde_yaml::from_str("{}").unwrap(),
        )
        .await
        .unwrap();
        let model = {
            let mut registry = gcx.providers.write().await;
            registry.add(Box::new(
                crate::providers::openai_codex::OpenAICodexProvider::default(),
            ));
            let mut other = crate::providers::xai_oauth::XAIOAuthProvider::default();
            other.oauth_tokens.access_token = "unrelated-bearer".into();
            other.oauth_tokens.expires_at = i64::MAX;
            registry.add(Box::new(other));
            BaseModelRecord {
                id: "xai_oauth/grok".into(),
                extra_headers: [(
                    OAUTH_AUTH_EPOCH_HEADER.into(),
                    registry.auth_epoch("xai_oauth").unwrap().to_string(),
                )]
                .into(),
                ..Default::default()
            }
        };
        let (entered, reached) = tokio::sync::oneshot::channel();
        let (finish, release) = std::sync::mpsc::channel();
        let worker = tokio::spawn({
            let gcx = gcx.clone();
            async move {
                commit_oauth_refresh(
                    &gcx,
                    &gcx.config_dir,
                    "openai_codex",
                    None,
                    true,
                    false,
                    |registry| registry.has_instance("openai_codex"),
                    move |value| {
                        entered.send(()).unwrap();
                        tokio::task::block_in_place(|| {
                            release.recv_timeout(std::time::Duration::from_secs(5))
                        })
                        .unwrap();
                        Ok(Some(value))
                    },
                    |_, _| panic!("concurrently replaced credentials must not publish"),
                )
                .await
            }
        });
        reached.await.unwrap();
        let read = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            prepare_oauth_dispatch_receipt(&gcx, &model),
        )
        .await;
        let write =
            tokio::time::timeout(std::time::Duration::from_secs(1), gcx.providers.write()).await;
        if let Ok(mut registry) = write {
            registry.remove("openai_codex");
        }
        finish.send(()).unwrap();
        assert_eq!(
            read.expect("unrelated resolve was blocked on disk")
                .unwrap()
                .unwrap()
                .model
                .api_key,
            "unrelated-bearer"
        );
        assert!(!worker.await.unwrap().unwrap());
    }

    #[tokio::test]
    async fn claude_disk_rotation_schedules_caps_refresh_only_for_account_change() {
        use super::*;
        use std::collections::BTreeMap;
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let id = "claude_code";
        let yaml = |access, refresh, workspace| {
            format!("enabled: true\noauth_tokens:\n  access_token: {access}\n  refresh_token: {refresh}\n  expires_at: {}\n  workspace_id: {workspace}\n", i64::MAX)
        };
        let initial = yaml("initial", "old-refresh", "workspace-a");
        let (epoch, caps_revision) = {
            let mut registry = gcx.providers.write().await;
            let observed = refact_providers::local_provider_config(
                BTreeMap::from([("claude_code.yaml".into(), Ok(initial))]),
                &[],
            );
            assert_eq!(
                registry.reconcile_disk(observed, 0, &Default::default()),
                Some(true)
            );
            (registry.auth_epoch(id).unwrap(), registry.caps_revision())
        };
        let caps = Arc::new(crate::caps::CodeAssistantCaps::default());
        crate::global_context::tests::install_stamped_caps(
            &gcx,
            caps.clone(),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_secs(),
        )
        .await;
        let generation = gcx.client_state_refresh.caps_generation();

        let rotated = yaml("rotated", "old-refresh", "workspace-a");
        config_store::write_provider_config(
            &gcx.config_dir,
            id,
            serde_yaml::from_str(&rotated).unwrap(),
        )
        .await
        .unwrap();
        let refreshed = force_refresh_claude_code_for_retry_checked(
            &gcx,
            &gcx.http_client,
            id,
            "initial",
            None,
            Some(reqwest::StatusCode::UNAUTHORIZED),
            Some(epoch),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(refreshed.active_oauth_tokens().access_token, "rotated");
        assert_eq!(gcx.client_state_refresh.caps_generation(), generation);
        assert!(Arc::ptr_eq(
            gcx.caps_state.read().await.caps.as_ref().unwrap(),
            &caps
        ));
        {
            let mut registry = gcx.providers.write().await;
            assert_eq!(registry.auth_epoch(id), Some(epoch));
            assert_eq!(registry.caps_revision(), caps_revision);
            let rev = registry.revision();
            let expected = registry.instance_revisions().clone();
            let on_disk =
                std::fs::read_to_string(config_store::provider_config_path(&gcx.config_dir, id))
                    .unwrap();
            let observed = refact_providers::local_provider_config(
                BTreeMap::from([("claude_code.yaml".into(), Ok(on_disk))]),
                &[id.into()],
            );
            assert_eq!(
                registry.reconcile_disk(observed, rev, &expected),
                Some(false)
            );
        }
        let other = yaml("other", "other-refresh", "workspace-b");
        config_store::write_provider_config(
            &gcx.config_dir,
            id,
            serde_yaml::from_str(&other).unwrap(),
        )
        .await
        .unwrap();
        let error = force_refresh_claude_code_for_retry_checked(
            &gcx,
            &gcx.http_client,
            id,
            "rotated",
            None,
            Some(reqwest::StatusCode::UNAUTHORIZED),
            Some(epoch),
        )
        .await
        .unwrap_err();
        assert!(error.contains("identity changed"));
        assert_ne!(gcx.providers.read().await.auth_epoch(id), Some(epoch));
        assert_ne!(gcx.client_state_refresh.caps_generation(), generation);
        assert!(Arc::ptr_eq(
            gcx.caps_state.read().await.caps.as_ref().unwrap(),
            &caps,
        ));
    }

    #[tokio::test]
    async fn persisted_oauth_rotation_preserves_caps_and_revoke_fences_stale_models() {
        use super::*;
        use crate::caps::caps::{BaseModelRecord, MODEL_BASE_PROVIDER_HEADER};
        use std::collections::BTreeMap;

        let gcx = crate::global_context::tests::make_test_gcx().await;
        let config = gcx.config_dir.join("providers.d");
        tokio::fs::create_dir_all(&config).await.unwrap();
        let config_path = config.join("xai-work.yaml");
        let original = "base_provider: xai_oauth\noauth_tokens:\n  access_token: old\n  refresh_token: old-refresh\n  expires_at: 1\n";
        tokio::fs::write(&config_path, original).await.unwrap();
        let expected = crate::providers::xai_oauth_flow::OAuthTokens {
            access_token: "old".into(),
            refresh_token: "old-refresh".into(),
            expires_at: 1,
        };
        let epoch = {
            let mut registry = gcx.providers.write().await;
            let revision = registry.revision();
            let revisions = registry.instance_revisions().clone();
            let observed = refact_providers::local_provider_config(
                BTreeMap::from([("xai-work.yaml".into(), Ok(original.to_owned()))]),
                &[],
            );
            assert_eq!(
                registry.reconcile_disk(observed, revision, &revisions),
                Some(true)
            );
            registry.auth_epoch("xai-work").unwrap()
        };
        let caps = Arc::new(crate::caps::CodeAssistantCaps::default());
        {
            crate::global_context::tests::install_stamped_caps(&gcx, caps.clone(), 100).await;
        }
        let generation = gcx.client_state_refresh.caps_generation();
        let caps_revision = gcx.providers.read().await.caps_revision();
        let model = BaseModelRecord {
            id: "xai-work/grok".into(),
            api_key: "old".into(),
            extra_headers: [
                (MODEL_BASE_PROVIDER_HEADER.to_owned(), "xai_oauth".into()),
                (OAUTH_AUTH_EPOCH_HEADER.to_owned(), epoch.to_string()),
            ]
            .into(),
            ..Default::default()
        };
        assert!(save_xai_refreshed_tokens(
            &gcx,
            &gcx.config_dir,
            "xai-work",
            &expected,
            "new",
            "new-refresh",
            i64::MAX
        )
        .await
        .unwrap());
        assert_eq!(gcx.client_state_refresh.caps_generation(), generation);
        assert!(Arc::ptr_eq(
            gcx.caps_state.read().await.caps.as_ref().unwrap(),
            &caps
        ));
        assert_eq!(gcx.providers.read().await.caps_revision(), caps_revision);
        {
            let mut registry = gcx.providers.write().await;
            let revision = registry.revision();
            let revisions = registry.instance_revisions().clone();
            let observed = refact_providers::local_provider_config(
                BTreeMap::from([(
                    "xai-work.yaml".into(),
                    tokio::fs::read_to_string(&config_path).await,
                )]),
                &[],
            );
            assert_eq!(
                registry.reconcile_disk(observed, revision, &revisions),
                Some(false)
            );
        }
        let fresh = resolve_live_oauth_model(&gcx, &model)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fresh.api_key, "new");
        assert_eq!(model.api_key, "old");
        let current = crate::providers::xai_oauth_flow::OAuthTokens {
            access_token: "new".into(),
            refresh_token: "new-refresh".into(),
            expires_at: i64::MAX,
        };
        assert!(
            save_xai_refreshed_tokens(&gcx, &gcx.config_dir, "xai-work", &current, "", "", 0)
                .await
                .unwrap()
        );
        assert_ne!(gcx.client_state_refresh.caps_generation(), generation);
        assert!(Arc::ptr_eq(
            gcx.caps_state.read().await.caps.as_ref().unwrap(),
            &caps,
        ));
        assert!(resolve_live_oauth_model(&gcx, &model).await.is_err());
    }

    #[tokio::test]
    async fn native_backend_ignores_stale_subscription_tokens() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let mut provider = crate::providers::claude_code::ClaudeCodeProvider::default();
        provider.transport.backend = refact_core::claude_backend::ClaudeBackend::Custom;
        provider.oauth_tokens.access_token = "stale".into();
        provider.oauth_tokens.refresh_token = "must-not-refresh".into();
        gcx.providers.write().await.add(Box::new(provider));
        let result = super::force_refresh_claude_code_for_retry(
            &gcx,
            &gcx.http_client,
            "claude_code",
            "stale",
            None,
            Some(reqwest::StatusCode::UNAUTHORIZED),
        )
        .await
        .unwrap();
        assert!(result.is_none());
        super::refresh_expiring_claude_code_tokens(&gcx).await;
        let registry = gcx.providers.read().await;
        let provider = registry
            .get("claude_code")
            .unwrap()
            .as_any()
            .downcast_ref::<crate::providers::claude_code::ClaudeCodeProvider>()
            .unwrap();
        assert_eq!(provider.oauth_tokens.refresh_token, "must-not-refresh");
    }

    #[tokio::test]
    async fn console_refresh_adopts_own_tokens_and_rejects_cross_mode_write() {
        use crate::providers::claude_code_oauth::{OAuthMode, OAuthTokens};
        use crate::providers::traits::ProviderTrait;
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let dir = gcx.config_dir.join("providers.d");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let yaml = serde_yaml::to_value(serde_json::json!({"backend":"anthropic", "auth_type":"oauth", "oauth_tokens":{"access_token":"subscription"}, "console_oauth_tokens":{"access_token":"fresh-console","refresh_token":"fresh-refresh","expires_at":i64::MAX}})).unwrap();
        tokio::fs::write(
            dir.join("claude_code.yaml"),
            serde_yaml::to_string(&yaml).unwrap(),
        )
        .await
        .unwrap();
        let mut provider = crate::providers::claude_code::ClaudeCodeProvider::default();
        provider.provider_settings_apply(yaml).unwrap();
        provider.console_oauth_tokens = OAuthTokens {
            access_token: "stale-console".into(),
            refresh_token: "stale-refresh".into(),
            expires_at: 1,
            ..Default::default()
        };
        gcx.providers.write().await.add(Box::new(provider));
        let adopted = super::force_refresh_claude_code_for_retry(
            &gcx,
            &gcx.http_client,
            "claude_code",
            "stale-console",
            None,
            Some(reqwest::StatusCode::UNAUTHORIZED),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(adopted.active_oauth_tokens().access_token, "fresh-console");
        assert_eq!(adopted.oauth_tokens.access_token, "subscription");
        let saved = super::save_claude_code_refreshed_tokens(
            &gcx,
            &gcx.config_dir,
            "claude_code",
            adopted.active_oauth_tokens(),
            &OAuthMode::Max,
            &OAuthTokens::default(),
        )
        .await
        .unwrap();
        assert!(!saved);
    }

    lazy_static::lazy_static! {
        static ref REFRESH_TRACKING_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    }

    fn refresh_tracking_test_guard() -> std::sync::MutexGuard<'static, ()> {
        REFRESH_TRACKING_TEST_LOCK
            .lock()
            .expect("refresh tracking test lock poisoned")
    }

    #[test]
    fn permanent_refresh_error_detects_invalid_grant() {
        assert!(super::is_permanent_refresh_error(
            r#"Token refresh failed (400 Bad Request): {"error":"invalid_grant"}"#
        ));
        assert!(super::is_permanent_refresh_error("INVALID_GRANT"));
        assert!(super::is_permanent_refresh_error("Invalid_Grant"));
        assert!(super::is_permanent_refresh_error(
            r#"Token refresh failed (400 Bad Request): {"error":{"code":"Invalid_Grant"}}"#
        ));
    }

    #[test]
    fn permanent_refresh_error_ignores_transient_failure() {
        for error in [
            "Token refresh request failed: operation timed out",
            "Token refresh failed (500 Internal Server Error)",
            "network connection reset by peer",
        ] {
            assert!(!super::is_permanent_refresh_error(error), "{error}");
        }
    }

    #[test]
    fn invalid_refresh_token_tracking_is_per_instance() {
        let _guard = refresh_tracking_test_guard();
        super::clear_refresh_tracking_for_test();
        super::mark_invalid_refresh_token("openai_codex", "same-refresh-token-test");

        assert!(super::is_invalid_refresh_token(
            "openai_codex",
            "same-refresh-token-test"
        ));
        assert!(!super::is_invalid_refresh_token(
            "openai_codex_2",
            "same-refresh-token-test"
        ));
        super::clear_invalid_refresh_token("openai_codex", "same-refresh-token-test");
        assert!(!super::is_invalid_refresh_token(
            "openai_codex",
            "same-refresh-token-test"
        ));

        super::clear_refresh_tracking_for_test();
    }

    #[tokio::test]
    async fn claude_code_refresh_adopts_tokens_written_by_another_process() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let config_dir = gcx.config_dir.clone();
        let providers_dir = config_dir.join("providers.d");
        tokio::fs::create_dir_all(&providers_dir).await.unwrap();
        tokio::fs::write(
            providers_dir.join("claude_code.yaml"),
            "oauth_tokens:\n  access_token: fresh-access\n  refresh_token: fresh-refresh\n  expires_at: 9223372036854775807\n",
        )
        .await
        .unwrap();
        let current = crate::providers::claude_code::ClaudeCodeProvider {
            oauth_tokens: crate::providers::claude_code_oauth::OAuthTokens {
                access_token: "stale-access".to_string(),
                refresh_token: "stale-refresh".to_string(),
                expires_at: 1,
                ..Default::default()
            },
            ..Default::default()
        };
        {
            let mut registry = gcx.providers.write().await;
            registry.add(Box::new(current));
        }
        let http_client = gcx.http_client.clone();

        let refreshed = super::force_refresh_claude_code_for_retry(
            &gcx,
            &http_client,
            "claude_code",
            "stale-access",
            None,
            Some(reqwest::StatusCode::UNAUTHORIZED),
        )
        .await
        .unwrap()
        .unwrap();

        assert_eq!(refreshed.oauth_tokens.access_token, "fresh-access");
        let registry = gcx.providers.read().await;
        let provider = registry.get("claude_code").unwrap();
        let provider = provider
            .as_any()
            .downcast_ref::<crate::providers::claude_code::ClaudeCodeProvider>()
            .unwrap();
        assert_eq!(provider.oauth_tokens.refresh_token, "fresh-refresh");
    }

    #[tokio::test]
    async fn claude_code_proactive_refresh_skips_already_renewed_expiry() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let current = crate::providers::claude_code::ClaudeCodeProvider {
            oauth_tokens: crate::providers::claude_code_oauth::OAuthTokens {
                access_token: "same-access".to_string(),
                refresh_token: "refresh".to_string(),
                expires_at: i64::MAX,
                ..Default::default()
            },
            ..Default::default()
        };
        {
            let mut registry = gcx.providers.write().await;
            registry.add(Box::new(current));
        }
        let http_client = gcx.http_client.clone();

        let refreshed = super::force_refresh_claude_code_for_retry(
            &gcx,
            &http_client,
            "claude_code",
            "same-access",
            Some(1),
            None,
        )
        .await
        .unwrap()
        .unwrap();

        assert_eq!(refreshed.oauth_tokens.access_token, "same-access");
        assert_eq!(refreshed.oauth_tokens.expires_at, i64::MAX);
    }

    #[test]
    fn claude_code_auth_retry_does_not_reuse_rejected_token_with_newer_expiry() {
        assert!(!super::proactive_refresh_can_reuse_newer_expiry(
            Some(1),
            Some(reqwest::StatusCode::UNAUTHORIZED),
            i64::MAX,
        ));
        assert!(super::proactive_refresh_can_reuse_newer_expiry(
            Some(1),
            None,
            i64::MAX,
        ));
    }

    #[tokio::test]
    async fn claude_code_refreshed_tokens_preserve_provider_identity() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let config_dir = gcx.config_dir.clone();
        let providers_dir = config_dir.join("providers.d");
        tokio::fs::create_dir_all(&providers_dir).await.unwrap();
        tokio::fs::write(
            providers_dir.join("claude-code-work.yaml"),
            "base_provider: claude_code\ndisplay_name: Work Claude\nenabled_models:\n  - claude-sonnet-4-6\noauth_tokens:\n  access_token: old\n  refresh_token: old-refresh\n  expires_at: 1\n",
        )
        .await
        .unwrap();
        let expected_tokens = crate::providers::claude_code_oauth::OAuthTokens {
            access_token: "old".to_string(),
            refresh_token: "old-refresh".to_string(),
            expires_at: 1,
            ..Default::default()
        };
        let provider = crate::providers::claude_code::ClaudeCodeProvider {
            enabled: true,
            enabled_models: vec!["claude-sonnet-4-6".to_string()],
            oauth_tokens: expected_tokens.clone(),
            ..Default::default()
        };
        {
            let mut registry = gcx.providers.write().await;
            registry.add(Box::new(crate::providers::instance::ProviderInstance::new(
                "claude-code-work",
                "claude_code",
                "Work Claude",
                Box::new(provider),
            )));
        }
        let refreshed_tokens = crate::providers::claude_code_oauth::OAuthTokens {
            access_token: "new".to_string(),
            refresh_token: "new-refresh".to_string(),
            expires_at: i64::MAX,
            ..Default::default()
        };

        let saved = super::save_claude_code_refreshed_tokens(
            &gcx,
            &config_dir,
            "claude-code-work",
            &expected_tokens,
            &crate::providers::claude_code_oauth::OAuthMode::Max,
            &refreshed_tokens,
        )
        .await
        .unwrap();

        assert!(saved);
        let yaml: serde_yaml::Value = serde_yaml::from_str(
            &tokio::fs::read_to_string(providers_dir.join("claude-code-work.yaml"))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(yaml["base_provider"].as_str(), Some("claude_code"));
        assert_eq!(yaml["display_name"].as_str(), Some("Work Claude"));
        assert_eq!(
            yaml["enabled_models"][0].as_str(),
            Some("claude-sonnet-4-6")
        );
        assert_eq!(yaml["oauth_tokens"]["access_token"].as_str(), Some("new"));
    }

    #[tokio::test]
    async fn claude_code_stale_refresh_does_not_overwrite_newer_login() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let config_dir = gcx.config_dir.clone();
        let providers_dir = config_dir.join("providers.d");
        tokio::fs::create_dir_all(&providers_dir).await.unwrap();
        tokio::fs::write(
            providers_dir.join("claude-code-work.yaml"),
            "base_provider: claude_code\ndisplay_name: Work Claude\noauth_tokens:\n  access_token: login-access\n  refresh_token: login-refresh\n  expires_at: 99\n",
        )
        .await
        .unwrap();
        let stale_tokens = crate::providers::claude_code_oauth::OAuthTokens {
            access_token: "old-access".to_string(),
            refresh_token: "old-refresh".to_string(),
            expires_at: 1,
            ..Default::default()
        };
        let provider = crate::providers::claude_code::ClaudeCodeProvider {
            oauth_tokens: crate::providers::claude_code_oauth::OAuthTokens {
                access_token: "login-access".to_string(),
                refresh_token: "login-refresh".to_string(),
                expires_at: 99,
                ..Default::default()
            },
            ..Default::default()
        };
        {
            let mut registry = gcx.providers.write().await;
            registry.add(Box::new(crate::providers::instance::ProviderInstance::new(
                "claude-code-work",
                "claude_code",
                "Work Claude",
                Box::new(provider),
            )));
        }
        let stale_refresh = crate::providers::claude_code_oauth::OAuthTokens {
            access_token: "stale-access".to_string(),
            refresh_token: "stale-refresh".to_string(),
            expires_at: i64::MAX,
            ..Default::default()
        };

        let saved = super::save_claude_code_refreshed_tokens(
            &gcx,
            &config_dir,
            "claude-code-work",
            &stale_tokens,
            &crate::providers::claude_code_oauth::OAuthMode::Max,
            &stale_refresh,
        )
        .await
        .unwrap();

        assert!(!saved);
        let yaml: serde_yaml::Value = serde_yaml::from_str(
            &tokio::fs::read_to_string(providers_dir.join("claude-code-work.yaml"))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            yaml["oauth_tokens"]["access_token"].as_str(),
            Some("login-access")
        );
        let registry = gcx.providers.read().await;
        let provider = registry.get("claude-code-work").unwrap();
        let provider = provider
            .as_any()
            .downcast_ref::<crate::providers::claude_code::ClaudeCodeProvider>()
            .unwrap();
        assert_eq!(provider.oauth_tokens.access_token, "login-access");
    }

    #[tokio::test]
    async fn refreshed_tokens_preserve_existing_provider_identity() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let config_dir = gcx.config_dir.clone();
        let providers_dir = config_dir.join("providers.d");
        tokio::fs::create_dir_all(&providers_dir).await.unwrap();
        tokio::fs::write(
            providers_dir.join("codex-prod.yaml"),
            "base_provider: openai_codex\ndisplay_name: Renamed Codex\noauth_tokens:\n  access_token: old\n  refresh_token: old-refresh\n  expires_at: 1\n",
        )
        .await
        .unwrap();
        let mut provider = crate::providers::openai_codex::OpenAICodexProvider::default();
        provider.oauth_tokens.access_token = "old".to_string();
        provider.oauth_tokens.refresh_token = "old-refresh".to_string();
        provider.oauth_tokens.expires_at = 1;
        let expected_tokens = provider.oauth_tokens.clone();
        {
            let mut registry = gcx.providers.write().await;
            registry.add(Box::new(crate::providers::instance::ProviderInstance::new(
                "codex-prod",
                "openai_codex",
                "Renamed Codex",
                Box::new(provider),
            )));
        }

        let saved = super::save_refreshed_tokens(
            &gcx,
            &config_dir,
            "codex-prod",
            &expected_tokens,
            "new",
            "new-refresh",
            i64::MAX,
            "",
        )
        .await
        .unwrap();
        assert!(saved);

        let yaml: serde_yaml::Value = serde_yaml::from_str(
            &tokio::fs::read_to_string(providers_dir.join("codex-prod.yaml"))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(yaml["base_provider"].as_str(), Some("openai_codex"));
        assert_eq!(yaml["display_name"].as_str(), Some("Renamed Codex"));
        assert_eq!(yaml["oauth_tokens"]["access_token"].as_str(), Some("new"));
    }

    #[tokio::test]
    async fn stale_refreshed_tokens_do_not_overwrite_newer_login() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let config_dir = gcx.config_dir.clone();
        let providers_dir = config_dir.join("providers.d");
        tokio::fs::create_dir_all(&providers_dir).await.unwrap();
        tokio::fs::write(
            providers_dir.join("codex-prod.yaml"),
            "base_provider: openai_codex\ndisplay_name: Codex\noauth_tokens:\n  access_token: login-access\n  refresh_token: login-refresh\n  expires_at: 99\n",
        )
        .await
        .unwrap();
        let stale_tokens = crate::providers::openai_codex_oauth::OAuthTokens {
            access_token: "old-access".to_string(),
            refresh_token: "old-refresh".to_string(),
            expires_at: 1,
            ..Default::default()
        };
        let mut provider = crate::providers::openai_codex::OpenAICodexProvider::default();
        provider.oauth_tokens = crate::providers::openai_codex_oauth::OAuthTokens {
            access_token: "login-access".to_string(),
            refresh_token: "login-refresh".to_string(),
            expires_at: 99,
            ..Default::default()
        };
        {
            let mut registry = gcx.providers.write().await;
            registry.add(Box::new(crate::providers::instance::ProviderInstance::new(
                "codex-prod",
                "openai_codex",
                "Codex",
                Box::new(provider),
            )));
        }

        let saved = super::save_refreshed_tokens(
            &gcx,
            &config_dir,
            "codex-prod",
            &stale_tokens,
            "stale-access",
            "stale-refresh",
            i64::MAX,
            "",
        )
        .await
        .unwrap();

        assert!(!saved);
        let yaml: serde_yaml::Value = serde_yaml::from_str(
            &tokio::fs::read_to_string(providers_dir.join("codex-prod.yaml"))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            yaml["oauth_tokens"]["access_token"].as_str(),
            Some("login-access")
        );
    }

    #[tokio::test]
    async fn stale_refreshed_tokens_do_not_recreate_deleted_provider() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let config_dir = gcx.config_dir.clone();
        let stale_tokens = crate::providers::openai_codex_oauth::OAuthTokens {
            access_token: "old-access".to_string(),
            refresh_token: "old-refresh".to_string(),
            expires_at: 1,
            ..Default::default()
        };

        let saved = super::save_refreshed_tokens(
            &gcx,
            &config_dir,
            "codex-prod",
            &stale_tokens,
            "stale-access",
            "stale-refresh",
            i64::MAX,
            "",
        )
        .await
        .unwrap();

        assert!(!saved);
        assert!(!config_dir.join("providers.d/codex-prod.yaml").exists());
        assert!(!gcx.providers.read().await.has_instance("codex-prod"));
    }
}
