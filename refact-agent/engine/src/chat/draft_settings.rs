use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use refact_chat_api::{GenerationBaseline, ResolveDraftSettingsRequest, ThreadParams};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::app_state::AppState;
use crate::call_validation::{ReasoningEffort, SamplingParameters};
use crate::caps::{ChatModelRecord, CodeAssistantCaps};
use super::prepare::{
    effective_context_window, model_type_defaults_for_thread, normalize_sampling,
    sampling_parameters_for_thread,
};
use super::versioned_settings::{OrdinaryPatch, PatchError, apply_ordinary_patch};

const RECEIPT_LIMIT: usize = 1024;
const RECEIPT_TTL: Duration = Duration::from_secs(8 * 60 * 60);

#[derive(Default)]
pub(crate) struct DraftReceipts(Mutex<ReceiptState>);

#[derive(Default)]
struct ReceiptState {
    rows: VecDeque<(Instant, Arc<DraftReceipt>)>,
    resolving: HashMap<String, Weak<()>>,
}

#[derive(Clone)]
pub(in crate::chat) struct DraftReceipt {
    chat_id: String,
    pub(super) thread: ThreadParams,
    pub(super) capabilities: Value,
    pub(super) caps: Arc<CodeAssistantCaps>,
    /// The publication the settings were resolved from; it carries the selected model's
    /// dispatch authority.
    pub(super) published: Arc<crate::global_context::PublishedChatCaps>,
    /// For an OAuth model, the auth epoch of the account its caps were projected under. The
    /// model's authority leaves rotating OAuth secrets out, so this is what refuses a send
    /// after an account switch that keeps the account's identity fields.
    auth_epoch: Option<u64>,
    pub(super) effective_project_root: Option<std::path::PathBuf>,
    /// Ordered, normalized roots authorized to contribute to initial context.
    pub(super) discovery_roots: Vec<std::path::PathBuf>,
    token: Uuid,
}

impl DraftReceipt {
    /// The selected model's pin: the authority and the account the draft was resolved
    /// under. A send never rebinds a confirmed draft to anything else.
    pub(super) fn provider_pin(&self, model_id: &str) -> super::stream_core::PublishedProvider {
        super::stream_core::PublishedProvider::published(model_id, &self.published)
            .with_account(self.auth_epoch)
    }

    /// Whether the selected model's provider is still on the account the draft was
    /// resolved under.
    pub(super) fn account_current(
        &self,
        authority: &refact_providers::ProviderDispatchAuthority,
    ) -> bool {
        self.provider_pin(&self.thread.model)
            .account_current(authority)
    }
}

#[derive(Clone)]
pub(in crate::chat) struct DraftAdmission {
    pub(super) receipt: Arc<DraftReceipt>,
    pub(super) digest: [u8; 32],
    pub(super) request_id: String,
}

impl DraftReceipts {
    fn begin_resolution(&self, chat_id: &str) -> Arc<()> {
        let mut state = self.0.lock().unwrap();
        state.resolving.retain(|_, epoch| epoch.strong_count() != 0);
        if let Some(epoch) = state.resolving.get(chat_id).and_then(Weak::upgrade) {
            return epoch;
        }
        let epoch = Arc::new(());
        state
            .resolving
            .insert(chat_id.to_owned(), Arc::downgrade(&epoch));
        epoch
    }

    fn issue(
        &self,
        epoch: &Arc<()>,
        mut receipt: DraftReceipt,
    ) -> Result<Arc<DraftReceipt>, DraftError> {
        let mut state = self.0.lock().unwrap();
        if !state
            .resolving
            .get(&receipt.chat_id)
            .is_some_and(|current| Weak::ptr_eq(current, &Arc::downgrade(epoch)))
        {
            return Err(DraftError::Stale);
        }
        let rows = &mut state.rows;
        let now = Instant::now();
        rows.retain(|(at, _)| now.duration_since(*at) < RECEIPT_TTL);
        if rows.len() >= RECEIPT_LIMIT {
            rows.pop_front();
        }
        receipt.token = Uuid::new_v4();
        let receipt = Arc::new(receipt);
        rows.push_back((now, receipt.clone()));
        Ok(receipt)
    }

    pub(super) fn get(&self, chat_id: &str, token: &str) -> Result<Arc<DraftReceipt>, DraftError> {
        let token = Uuid::parse_str(token).map_err(|_| DraftError::Stale)?;
        self.0
            .lock()
            .unwrap()
            .rows
            .iter()
            .rev()
            .find_map(|(at, receipt)| {
                (receipt.token == token && receipt.chat_id == chat_id && at.elapsed() < RECEIPT_TTL)
                    .then(|| receipt.clone())
            })
            .ok_or(DraftError::Stale)
    }

    pub(super) fn is_live(&self, chat_id: &str, receipt: &Arc<DraftReceipt>) -> bool {
        receipt.chat_id == chat_id
            && self
                .0
                .lock()
                .unwrap()
                .rows
                .iter()
                .any(|(at, current)| Arc::ptr_eq(current, receipt) && at.elapsed() < RECEIPT_TTL)
    }

    pub(super) fn retire(&self, chat_id: &str) {
        let mut state = self.0.lock().unwrap();
        state.rows.retain(|(_, receipt)| receipt.chat_id != chat_id);
        state.resolving.remove(chat_id);
    }
}

#[derive(Debug)]
pub(super) enum DraftError {
    Stale,
    Discovering,
    Unavailable(String),
    Mode,
    ModesUnreadable(String),
    ReasoningMode(String),
    Limits,
    Patch(PatchError),
}

impl DraftError {
    pub(super) fn wire(self) -> (StatusCode, &'static str, String) {
        match self {
            Self::Stale => (StatusCode::CONFLICT, "draft_settings_stale", "Draft settings are no longer valid. Resolve and confirm the settings again before sending.".into()),
            Self::Discovering => (StatusCode::SERVICE_UNAVAILABLE, "draft_model_discovering", "Model discovery is not ready. Try resolving the draft settings again shortly.".into()),
            Self::Unavailable(model) => (StatusCode::CONFLICT, "draft_model_unavailable", if model.is_empty() { "No default chat model is configured. Choose a model.".into() } else { format!("The chat model '{model}' is unavailable. Choose a model or restore its provider.") }),
            Self::Mode => (StatusCode::CONFLICT, "mode_unavailable", "The requested chat policy is unavailable.".into()),
            Self::ModesUnreadable(reason) => (
                StatusCode::CONFLICT,
                "chat_modes_unreadable",
                format!("Chat policy configuration could not be loaded ({reason}). Fix the configuration, then try again."),
            ),
            Self::ReasoningMode(reason) => (StatusCode::CONFLICT, "reasoning_mode_unavailable", reason),
            Self::Limits => (StatusCode::CONFLICT, "draft_settings_limits", "The draft settings exceed the selected model's limits. Adjust the chat settings before sending.".into()),
            Self::Patch(PatchError::DisallowedField) => (StatusCode::FORBIDDEN, "settings_field_not_allowed", "This setting is not allowed in an ordinary draft.".into()),
            Self::Patch(_) => (StatusCode::BAD_REQUEST, "invalid_settings_patch", "Invalid draft settings patch.".into()),
        }
    }
}

pub(crate) fn ordinary_thread(thread: &ThreadParams) -> bool {
    thread.task_meta.is_none()
        && thread.buddy_meta.is_none()
        && thread.parent_id.is_none()
        && thread.link_type.is_none()
        && thread
            .root_chat_id
            .as_ref()
            .is_none_or(|root| root == &thread.id)
}

pub(super) fn clear_generation_overrides(thread: &mut ThreadParams) {
    thread.max_tokens = None;
    thread.temperature = None;
    thread.frequency_penalty = None;
    thread.boost_reasoning = None;
    thread.reasoning_effort = None;
    thread.thinking_budget = None;
}

pub(super) fn capture_baseline(
    caps: &CodeAssistantCaps,
    thread: &ThreadParams,
    model: &ChatModelRecord,
) -> GenerationBaseline {
    let defaults =
        model_type_defaults_for_thread(&caps.user_defaults, &caps.defaults, thread, &model.base.id);
    let mut sampling = SamplingParameters {
        max_new_tokens: defaults.max_new_tokens.unwrap_or_default(),
        temperature: defaults.temperature.or(model.default_temperature),
        top_p: defaults.top_p,
        frequency_penalty: model.default_frequency_penalty,
        reasoning_effort: defaults
            .reasoning_effort
            .as_deref()
            .and_then(ReasoningEffort::from_str_opt),
        thinking_budget: defaults.thinking_budget,
        ..Default::default()
    };
    normalize_sampling(
        &mut sampling,
        model,
        effective_context_window(model.base.n_ctx, thread.context_tokens_cap),
        true,
    );
    GenerationBaseline {
        model: model.base.id.clone(),
        boost_reasoning: defaults.boost_reasoning.unwrap_or(false),
        reasoning_effort: sampling
            .reasoning_effort
            .as_ref()
            .map(ReasoningEffort::to_string),
        thinking_budget: sampling.thinking_budget,
        max_tokens: sampling.max_new_tokens,
        temperature: sampling.temperature,
        top_p: sampling.top_p,
        frequency_penalty: sampling.frequency_penalty,
    }
}

pub(super) fn capabilities(model: &ChatModelRecord) -> Value {
    json!({
        "id": model.base.id,
        "name": model.base.name,
        "endpoint": model.base.endpoint,
        "wire": model.base.wire_format,
        "context": effective_context_window(model.base.n_ctx, None),
        "output": model.max_output_tokens,
        "thinking": model.max_thinking_tokens,
        "budget": model.supports_thinking_budget,
        "adaptive": model.supports_adaptive_thinking_budget,
        "effort": model.reasoning_effort_options,
        "codex_reasoning": model.live_fields.codex_reasoning,
        "temperature": model.supports_temperature,
        "tools": model.supports_tools,
        "parallel": model.supports_parallel_tools,
        "strict_tools": model.supports_strict_tools,
        "multimodal": model.supports_multimodality,
        "supports_vision": model.supports_vision,
        "supports_audio": model.supports_audio,
        "supports_video": model.supports_video,
        "supports_pdf": model.supports_pdf,
        "supports_file_upload": model.supports_file_upload,
        "selected_provider": model.selected_provider,
    })
}

pub(super) fn resolve_model(
    caps: &Arc<CodeAssistantCaps>,
    id: &str,
) -> Option<Arc<ChatModelRecord>> {
    // Unlike the legacy resolver, neither an empty ID nor a fine-tune alias
    // may select a different record than the one being confirmed.
    if id.is_empty() || !caps.chat_models.contains_key(id) {
        return None;
    }
    crate::caps::resolve_chat_model(caps.clone(), id)
        .ok()
        .filter(|model| model.base.enabled && model.base.id == id)
}

pub(super) fn effective_sampling(
    caps: &CodeAssistantCaps,
    thread: &ThreadParams,
    model: &ChatModelRecord,
) -> Result<SamplingParameters, DraftError> {
    super::codex_modes::validate(thread, model).map_err(DraftError::ReasoningMode)?;
    let context = effective_context_window(model.base.n_ctx, thread.context_tokens_cap);
    let full_context = effective_context_window(model.base.n_ctx, None);
    let output_limit = model
        .max_output_tokens
        .filter(|&n| n > 0)
        .unwrap_or(context)
        .min(context);
    let invalid = thread.context_tokens_cap.is_some_and(|n| n > full_context)
        || thread.auto_compression_cap.is_some_and(|n| n > context)
        || thread.max_tokens.is_some_and(|n| n > output_limit)
        || thread.thinking_budget.is_some_and(|n| {
            n > output_limit || model.max_thinking_tokens.is_some_and(|limit| n > limit)
        });
    if invalid {
        return Err(DraftError::Limits);
    }
    let mut sampling =
        sampling_parameters_for_thread(&caps.user_defaults, &caps.defaults, thread, &model.base.id);
    normalize_sampling(&mut sampling, model, context, true);
    if sampling.thinking_budget.is_some_and(|n| {
        n > sampling.max_new_tokens || model.max_thinking_tokens.is_some_and(|limit| n > limit)
    }) {
        return Err(DraftError::Limits);
    }
    Ok(sampling)
}

pub(super) fn confirmed_fields_equal(a: &ThreadParams, b: &ThreadParams) -> bool {
    super::handlers::instant_settings::PinnedOrdinary::capture(a)
        == super::handlers::instant_settings::PinnedOrdinary::capture(b)
        && a.auto_compression_cap == b.auto_compression_cap
        && a.auto_compression_cap_pending == b.auto_compression_cap_pending
}

pub(super) fn seed_fresh_thread(
    thread: &mut ThreadParams,
    caps: &CodeAssistantCaps,
    modes: &crate::yaml_configs::customization_types::ProjectRegistry,
    patch: Option<&OrdinaryPatch>,
    model: Option<&ChatModelRecord>,
) -> Result<crate::yaml_configs::customization_types::ModeConfig, DraftError> {
    let mode = patch.and_then(OrdinaryPatch::mode).unwrap_or(&thread.mode);
    let config = crate::yaml_configs::customization_registry::resolve_mode_for_model(
        modes,
        mode,
        model.map(|model| model.base.id.as_str()),
    )
    .ok_or(DraftError::Mode)?;
    thread.auto_enrichment_enabled = Some(true);
    thread.code_mode_enabled = Some(true);
    if let Some(value) = config.thread_defaults.include_project_info {
        thread.include_project_info = value;
    }
    thread.auto_approve_editing_tools = config
        .thread_defaults
        .auto_approve_editing_tools
        .unwrap_or(false);
    thread.auto_approve_dangerous_commands = config
        .thread_defaults
        .auto_approve_dangerous_commands
        .unwrap_or(false);
    if let Some(patch) = patch {
        apply_ordinary_patch(thread, patch);
    }
    if let Some(model) = model {
        thread.model.clone_from(&model.base.id);
        thread.generation_baseline = Some(capture_baseline(caps, thread, model));
        thread.resolve_pending_compression_cap(Some(effective_context_window(
            model.base.n_ctx,
            None,
        )));
        effective_sampling(caps, thread, model)?;
    }
    Ok(config)
}

fn normalize_patch(
    request: &ResolveDraftSettingsRequest,
) -> Result<Option<OrdinaryPatch>, DraftError> {
    let mut fields = match request.patch.as_ref() {
        None => serde_json::Map::new(),
        Some(Value::Object(fields)) => fields.clone(),
        Some(_) => return Err(DraftError::Patch(PatchError::EmptyOrNotObject)),
    };
    for (name, value) in [("mode", &request.mode), ("model", &request.model)] {
        if let Some(value) = value {
            let value = json!(value);
            if fields
                .insert(name.to_owned(), value.clone())
                .is_some_and(|old| old != value)
            {
                return Err(DraftError::Patch(PatchError::InvalidValue));
            }
        }
    }
    if fields.is_empty() {
        Ok(None)
    } else {
        OrdinaryPatch::normalize(&Value::Object(fields))
            .map(Some)
            .map_err(DraftError::Patch)
    }
}

pub(super) async fn resolve(
    app: &AppState,
    chat_id: &str,
    request: ResolveDraftSettingsRequest,
) -> Result<Value, DraftError> {
    let patch = normalize_patch(&request)?;
    let epoch = app.gcx.draft_settings.begin_resolution(chat_id);
    if app.chat.sessions.read().await.contains_key(chat_id)
        || super::trajectories::find_trajectory_or_buddy_path(app.gcx.clone(), chat_id)
            .await
            .is_some()
    {
        return Err(DraftError::Stale);
    }
    let previous = request
        .draft_settings_token
        .as_deref()
        .map(|token| app.gcx.draft_settings.get(chat_id, token))
        .transpose()?;
    use crate::client_state::refresh::{activate_fresh_chat_modes};

    let published = app
        .gcx
        .published_chat_caps
        .load_full()
        .ok_or(DraftError::Discovering)?;
    let folders = app
        .gcx
        .documents_state
        .workspace_folders
        .lock()
        .unwrap()
        .clone();
    let modes = activate_fresh_chat_modes(&app.gcx, &folders)
        .await
        .ok_or(DraftError::Stale)?
        .map_err(|error| {
            if previous.as_ref().is_some_and(|receipt| {
                receipt.effective_project_root != error.effective_project_root
            }) {
                DraftError::Stale
            } else {
                DraftError::ModesUnreadable(error.detail)
            }
        })?;
    if previous
        .as_ref()
        .is_some_and(|receipt| receipt.effective_project_root != modes.effective_project_root)
    {
        return Err(DraftError::Stale);
    }
    #[cfg(test)]
    crate::client_state::refresh::before_scope_commit("issue-defaults").await;
    let defaults = published
        .project_defaults_for(modes.effective_project_root.as_deref())
        .await;
    let caps = &published.for_project(&defaults);
    let mut thread = previous.as_ref().map_or_else(
        || ThreadParams {
            id: chat_id.to_owned(),
            auto_enrichment_enabled: Some(true),
            ..Default::default()
        },
        |receipt| receipt.thread.clone(),
    );
    // Draft settings are live, not historical metadata. The legacy flag cannot opt out.
    thread.code_mode_enabled = Some(true);
    let selected = patch
        .as_ref()
        .and_then(OrdinaryPatch::model)
        .or_else(|| {
            previous
                .as_ref()
                .map(|receipt| receipt.thread.model.as_str())
        })
        .unwrap_or(&caps.defaults.chat_default_model);
    let model = match resolve_model(caps, selected) {
        Some(model) => model,
        None => return Err(DraftError::Unavailable(selected.to_owned())),
    };
    let selected = selected.to_owned();
    // The account the selected model's caps were projected under: an OAuth record carries
    // its auth epoch, while a static credential is part of the model's own authority.
    let pin = super::stream_core::PublishedProvider::published(&selected, &published).with_account(
        crate::providers::oauth_refresh::model_oauth_auth_epoch(&model.base),
    );
    let signature = capabilities(&model);
    let model_changed = thread.model != selected;
    if !model_changed
        && previous
            .as_ref()
            .is_some_and(|previous| previous.capabilities != signature)
    {
        return Err(DraftError::Stale);
    }
    if model_changed {
        clear_generation_overrides(&mut thread);
    }
    thread.model = selected.clone();
    let mode = patch
        .as_ref()
        .and_then(OrdinaryPatch::mode)
        .unwrap_or(&thread.mode)
        .to_owned();
    let config = crate::yaml_configs::customization_registry::resolve_mode_for_model(
        &modes.registry,
        &mode,
        Some(&selected),
    )
    .ok_or(DraftError::Mode)?;
    if previous.is_none() || thread.mode != mode {
        if let Some(value) = config.thread_defaults.include_project_info {
            thread.include_project_info = value;
        }
    }
    if let Some(patch) = &patch {
        apply_ordinary_patch(&mut thread, patch);
    }
    if model_changed {
        thread.generation_baseline = Some(capture_baseline(caps, &thread, &model));
    }
    thread.resolve_pending_compression_cap(Some(effective_context_window(model.base.n_ctx, None)));
    let sampling = effective_sampling(caps, &thread, &model)?;
    let publication = crate::client_state::refresh::ScopePublications::capture(&app.gcx);
    let workspace = super::preamble_cache::Revision::read(&app.gcx);
    let discovery_roots = workspace.discovery_roots().to_vec();
    let effective = discovery_roots.first().cloned();
    #[cfg(test)]
    crate::client_state::refresh::before_scope_commit("issue").await;
    let receipt = super::trajectory_archive::with_trajectory_mutation_lock(async {
        if super::trajectories::find_trajectory_or_buddy_path(app.gcx.clone(), chat_id)
            .await
            .is_some()
        {
            return Err(DraftError::Stale);
        }
        let sessions = app.chat.sessions.read().await;
        if sessions.contains_key(chat_id)
            || super::session_runtime::reserved_for_delete(&app.chat.sessions, chat_id)
        {
            return Err(DraftError::Stale);
        }
        // Hold the sessions read guard across issuance; guarded insertion retires under the write guard.
        let (roots, _registry) = workspace
            .try_pin_workspace(&app.gcx)
            .ok_or(DraftError::Stale)?;
        if effective != modes.effective_project_root
            || !publication.scope_is_current(&app.gcx, effective.as_deref(), &folders, &roots)
        {
            return Err(DraftError::Stale);
        }
        let authority = &app.gcx.provider_dispatch_authority;
        if !pin.account_current(authority) {
            // The account changed after the selected model's caps were projected.
            return Err(DraftError::Stale);
        }
        if pin.verify_published(authority).is_err() {
            return Err(DraftError::Unavailable(selected.clone()));
        }
        app.gcx.draft_settings.issue(
            &epoch,
            DraftReceipt {
                chat_id: chat_id.to_owned(),
                thread,
                capabilities: signature,
                caps: caps.clone(),
                published: published.clone(),
                auth_epoch: pin.account(),
                effective_project_root: modes.effective_project_root.clone(),
                discovery_roots,
                token: Uuid::nil(),
            },
        )
    })
    .await?;
    let thread = &receipt.thread;
    Ok(json!({
        "status": "resolved",
        "client_request_id": request.client_request_id,
        "draft_settings_token": receipt.token,
        "settings": {
            "model": thread.model,
            "mode": thread.mode,
            "boost_reasoning": sampling.boost_reasoning,
            "reasoning_effort": if super::codex_modes::selected(thread).is_some() {
                thread.reasoning_effort.clone()
            } else {
                sampling.reasoning_effort.as_ref().map(ReasoningEffort::to_string)
            },
            "thinking_budget": sampling.thinking_budget,
            "max_tokens": sampling.max_new_tokens,
            "temperature": sampling.temperature,
            "top_p": sampling.top_p,
            "frequency_penalty": sampling.frequency_penalty,
            "include_project_info": thread.include_project_info,
            "context_tokens_cap": thread.context_tokens_cap,
            "auto_compression_cap": thread.auto_compression_cap,
            "tool_use": thread.tool_use,
            "parallel_tool_calls": thread.parallel_tool_calls,
            "auto_enrichment_enabled": thread.auto_enrichment_enabled,
            "code_mode_enabled": thread.code_mode_enabled,
            "auto_compact_enabled": thread.auto_compact_enabled,
        },
    }))
}
