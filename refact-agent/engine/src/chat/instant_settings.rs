use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use refact_chat_api::versioned_settings::{SettingsIncarnation, SettingsRevision};
use refact_chat_api::{SendEvent, SettingsMutationRequest, SettingsMutationStatus};
use refact_core::claude_backend::{ClaudeBackend, ClaudeTransportConfig};
use serde_json::{json, Value};

use crate::app_state::AppState;
use crate::call_validation::ChatMessage;
use crate::client_state::refresh::FreshChatModes;
use crate::chat::stream_core::LlmStreamError;
use crate::chat::types::{ChatEvent, ChatSession, SessionState, ThreadParams};
use crate::chat::versioned_settings::{
    apply_ordinary_patch, MutationOutcome, MutationStatus, OrdinaryPatch, PatchError, SettingsCas,
    SettingsConflict, SettingsMutation,
};

pub(crate) struct SettingsState {
    pub(crate) cas: SettingsCas,
    observed: Option<Value>,
    pub(crate) queued: HashMap<String, SendPin>,
    preparing: Option<(String, SendPin)>,
    pub(crate) browser: Option<(String, SendPin)>,
    pub(crate) awaiting_dispatch: Option<SettingsPin>,
    pub(crate) dispatched: bool,
    pub(crate) awaiting_message_id: Option<String>,
    pub(crate) sends: crate::chat::send_events::SendLedger,
    pub(crate) prompt: crate::chat::prompt_run::PromptRun,
    pub(crate) turn_settings: Option<Arc<PinnedOrdinary>>,
    pub(in crate::chat) fresh_modes: Option<Arc<FreshChatModes>>,
    pub(in crate::chat) last_admitted_modes: Option<Arc<FreshChatModes>>,
    pub(in crate::chat) draft_admission: Option<crate::chat::draft_settings::DraftAdmission>,
    auto_enrichment_only_versions: Option<(u64, u64)>,
    auto_enrichment_disabled_revision: Option<SettingsRevision>,
}

impl Default for SettingsState {
    fn default() -> Self {
        Self {
            cas: SettingsCas::new(SettingsIncarnation::fresh()),
            observed: None,
            queued: HashMap::new(),
            preparing: None,
            browser: None,
            awaiting_dispatch: None,
            dispatched: false,
            awaiting_message_id: None,
            sends: Default::default(),
            prompt: Default::default(),
            turn_settings: None,
            fresh_modes: None,
            last_admitted_modes: None,
            draft_admission: None,
            auto_enrichment_only_versions: None,
            auto_enrichment_disabled_revision: None,
        }
    }
}

fn sampling(thread: &ThreadParams) -> Value {
    json!({
        "generation_baseline": thread.generation_baseline,
        "boost_reasoning": thread.boost_reasoning,
        "reasoning_effort": thread.reasoning_effort,
        "thinking_budget": thread.thinking_budget,
        "temperature": thread.temperature,
        "frequency_penalty": thread.frequency_penalty,
        "max_tokens": thread.max_tokens,
    })
}

fn send_settings(thread: &ThreadParams) -> Value {
    json!({
        "sampling": sampling(thread),
        "model": thread.model,
        "mode": thread.mode,
        "tool_use": thread.tool_use,
        "parallel_tool_calls": thread.parallel_tool_calls,
        "context_tokens_cap": thread.context_tokens_cap,
        "include_project_info": thread.include_project_info,
        "auto_approve_editing_tools": thread.auto_approve_editing_tools,
        "auto_approve_dangerous_commands": thread.auto_approve_dangerous_commands,
        "autonomous_no_confirm": thread.autonomous_no_confirm,
        "auto_enrichment_enabled": thread.auto_enrichment_enabled,
        "code_mode_enabled": thread.code_mode_enabled,
        "auto_compact_enabled": thread.auto_compact_enabled,
        "task_meta": thread.task_meta,
        "buddy_meta": thread.buddy_meta,
        "parent_id": thread.parent_id,
        "root_chat_id": thread.root_chat_id.as_deref().filter(|root| *root != thread.id),
        "link_type": thread.link_type,
        "worktree": thread.worktree,
        "browser_meta": thread.browser_meta,
        "recovery_policy": thread.recovery_policy,
    })
}

impl SettingsState {
    fn observe(&mut self, thread: &ThreadParams) -> bool {
        self.observe_with(thread, SettingsIncarnation::fresh)
    }

    fn observe_with(
        &mut self,
        thread: &ThreadParams,
        rollover: impl FnOnce() -> SettingsIncarnation,
    ) -> bool {
        let next = send_settings(thread);
        let changed = self
            .observed
            .replace(next)
            .is_some_and(|last| Some(&last) != self.observed.as_ref());
        if changed && self.cas.advance().is_err() {
            self.cas = SettingsCas::new(rollover());
        }
        changed
    }

    pub(crate) fn observe_cas_application(&mut self, thread: &ThreadParams) {
        self.observed = Some(send_settings(thread));
    }

    pub(crate) fn claim_queued(&mut self, request_id: &str) {
        if let Some(pin) = self.queued.remove(request_id) {
            if let Some(timing) = &pin.timing {
                timing.mark(crate::chat::request_timing::Stage::Claim);
            }
            self.begin_preparation(request_id, pin);
        }
    }

    pub(crate) fn begin_preparation(&mut self, request_id: &str, pin: SendPin) {
        debug_assert!(self.preparing.is_none());
        self.preparing = Some((request_id.to_owned(), pin));
    }

    pub(crate) fn preparing_pin(&self, request_id: &str) -> Option<&SendPin> {
        self.preparing
            .as_ref()
            .filter(|(id, _)| id == request_id)
            .map(|(_, pin)| pin)
    }

    pub(in crate::chat) fn cancel_preparing_hook(&self) {
        if let Some((_, pin)) = &self.preparing {
            pin.hook_cancellation.cancel();
        }
    }

    pub(in crate::chat) fn cancel_prompt_hooks(&self) {
        self.cancel_preparing_hook();
        for pin in self
            .queued
            .values()
            .chain(self.browser.iter().map(|(_, pin)| pin))
        {
            pin.hook_cancellation.cancel();
        }
    }

    pub(crate) fn take_preparing(&mut self, request_id: &str) -> Option<SendPin> {
        self.preparing_pin(request_id)?;
        self.preparing.take().map(|(_, pin)| pin)
    }

    pub(crate) fn take_browser(&mut self, pending_message_id: &str) -> Option<SendPin> {
        if self
            .browser
            .as_ref()
            .is_some_and(|(id, _)| id == pending_message_id)
        {
            self.browser.take().map(|(_, pin)| pin)
        } else {
            None
        }
    }

    pub(crate) fn park_browser(&mut self, pending_message_id: String, pin: SendPin) {
        debug_assert!(self.browser.is_none());
        self.browser = Some((pending_message_id, pin));
    }

    /// A system-resolved default compression cap is not a user change: carry live pins forward.
    pub(crate) fn refresh_resolved_compression(
        &self,
        before: &CompressionCapFence,
        after: &CompressionCapFence,
    ) {
        let pins = self
            .queued
            .values()
            .chain(self.preparing.iter().map(|(_, pin)| pin))
            .chain(self.browser.iter().map(|(_, pin)| pin))
            .map(|pin| &pin.compression_cap)
            .chain(
                self.awaiting_dispatch
                    .iter()
                    .map(|pin| &pin.compression_cap),
            );
        for fence in pins {
            if let Ok(mut fence) = fence.lock() {
                if *fence == *before {
                    *fence = after.clone();
                }
            }
        }
    }
}

impl ChatSession {
    pub(crate) fn compression_cap_fence(&self) -> Arc<std::sync::Mutex<CompressionCapFence>> {
        Arc::new(std::sync::Mutex::new(CompressionCapFence::capture(self)))
    }

    pub fn settings_revision(&self) -> SettingsRevision {
        let mut state = self.settings.lock().unwrap();
        state.observe(&self.thread);
        state.cas.current()
    }

    pub(crate) fn reset_settings_incarnation(&mut self) {
        let state = self.settings.get_mut().unwrap();
        state.cas = SettingsCas::new(SettingsIncarnation::fresh());
        state.observed = None;
        state.draft_admission = None;
        state.fresh_modes = None;
        state.last_admitted_modes = None;
    }

    pub(crate) fn has_queued_settings_pin(&self, request_id: &str) -> bool {
        self.settings
            .lock()
            .unwrap()
            .queued
            .contains_key(request_id)
    }

    pub(in crate::chat) fn select_send_modes(
        &self,
        gcx: &crate::global_context::GlobalContext,
    ) -> Option<Arc<FreshChatModes>> {
        self.select_send_modes_for_admission(gcx, None)
    }

    pub(super) fn select_send_modes_for_admission(
        &self,
        gcx: &crate::global_context::GlobalContext,
        prospective_scope: Option<&crate::yaml_configs::mode_scope::ModeScope>,
    ) -> Option<Arc<FreshChatModes>> {
        if self.thread.worktree.is_some()
            || !super::super::draft_settings::ordinary_thread(&self.thread)
        {
            return None;
        }
        let state = self.settings.lock().unwrap();
        let root = self
            .send_mode_project_root()
            .or_else(|| prospective_scope.and_then(|scope| scope.root()));
        let matches_root = |modes: &&Arc<FreshChatModes>| {
            modes
                .effective_project_root
                .as_ref()
                .map(|root| root.as_path())
                == root
        };
        let refresh = &gcx.client_state_refresh;
        let root = root.map(std::path::Path::to_path_buf);
        state
            .fresh_modes
            .as_ref()
            .filter(matches_root)
            .cloned()
            .or_else(|| refresh.committed_project_modes(root.as_ref()))
            .or_else(|| {
                use crate::yaml_configs::mode_scope::ModeScope;
                let scope = root.clone().map_or(ModeScope::Global, ModeScope::Project);
                gcx.committed_registries.send_modes_snapshot(gcx, &scope)
            })
            .or_else(|| {
                state
                    .last_admitted_modes
                    .as_ref()
                    .filter(matches_root)
                    .cloned()
            })
            .or_else(|| refresh.committed_chat_modes(root.as_ref()))
            .or_else(|| {
                let storage_root = root.clone().unwrap_or_else(|| gcx.config_dir.clone());
                Some(refresh.shipped_snapshot(root, storage_root))
            })
    }

    fn send_mode_project_root(&self) -> Option<&std::path::Path> {
        self.work_project_root
            .as_deref()
            .or_else(|| self.admission_scope.as_ref().and_then(|scope| scope.root()))
    }

    pub(crate) fn committed_dispatch_modes(&self) -> Option<Arc<FreshChatModes>> {
        self.settings
            .lock()
            .unwrap()
            .awaiting_dispatch
            .as_ref()?
            .committed_modes
            .clone()
    }

    /// Re-evaluate a retained ordinary Send against committed inputs, before any provider
    /// handoff. A confirmed draft is immutable. This never changes the requested model,
    /// mode, message, destination project, or queue position.
    pub(crate) fn rebind_unsent_reply(
        &mut self,
        gcx: &crate::global_context::GlobalContext,
    ) -> bool {
        if !admission_scope_open(self)
            || gcx.shutdown.is_cancelled()
            || self.execution_abort.load(Ordering::Acquire)
            || self.user_interrupt_flag.load(Ordering::Acquire)
            || self.draft_message.is_some()
            || self.thread.worktree.is_some()
            || !super::super::draft_settings::ordinary_thread(&self.thread)
        {
            return false;
        }
        let (mut pin, message_id) = {
            let state = self.settings.get_mut().unwrap();
            let Some(pin) = state
                .awaiting_dispatch
                .clone()
                .filter(|pin| pin.draft_receipt.is_none())
            else {
                return false;
            };
            if state.dispatched {
                return false;
            }
            (pin, state.awaiting_message_id.clone())
        };
        if message_id.as_ref().is_none_or(|id| {
            self.messages
                .iter()
                .rev()
                .find(|m| m.role == "user")
                .is_none_or(|m| &m.message_id != id)
        }) {
            return false;
        }
        let Some(modes) = self.select_send_modes(gcx) else {
            return false;
        };
        let Some(publication) = gcx.published_chat_caps.load_full() else {
            return false;
        };
        if publication.effective_project_root() != modes.effective_project_root.as_deref()
            || modes.effective_project_root.as_deref() != self.send_mode_project_root()
        {
            // No same-scope committed tuple yet. Never project another project's defaults.
            return false;
        }
        let revision = self.settings_revision();
        let scope_changed = pin.revision.incarnation() != revision.incarnation()
            || pin
                .committed_modes
                .as_ref()
                .is_some_and(|old| old.effective_project_root != modes.effective_project_root);
        if scope_changed && super::super::generation::provider_history_started(self) {
            // A previous provider context may already contain the old project's data.
            return false;
        }
        if !scope_changed
            && pin
                .caps
                .as_ref()
                .is_some_and(|old| Arc::ptr_eq(old, &publication.caps))
            && pin
                .committed_modes
                .as_ref()
                .is_some_and(|old| Arc::ptr_eq(old, &modes))
        {
            return false;
        }
        let thread = self.effective_thread();
        let Ok(model) = crate::caps::resolve_chat_model(publication.caps.clone(), &thread.model)
        else {
            return false;
        };
        if !pin.model_id.is_empty() && pin.model_id != model.base.id {
            return false;
        }
        if crate::yaml_configs::customization_registry::resolve_mode_for_model(
            &modes.registry,
            crate::yaml_configs::customization_registry::map_legacy_mode_to_id(&thread.mode),
            Some(&model.base.id),
        )
        .is_none()
        {
            return false;
        }
        let Some(_publication_guard) =
            gcx.try_pin_chat_caps(|current| std::ptr::eq(current, &*publication))
        else {
            return false;
        };
        if scope_changed {
            // Drop only the preamble that this engine installed before handoff; never delete
            // or move a user message or transplant a previously sent provider history.
            self.clear_unsent_preamble_for_rebind();
        }
        pin.revision = revision;
        pin.compression_cap = self.compression_cap_fence();
        pin.caps = Some(publication.caps.clone());
        pin.caps_error = None;
        pin.model_id = model.base.id.clone();
        pin.committed_modes = Some(modes);
        self.tool_catalog = None;
        self.settings.get_mut().unwrap().awaiting_dispatch = Some(pin);
        true
    }

    pub(crate) fn has_pending_settings_dispatch(&self) -> bool {
        self.settings.lock().unwrap().awaiting_dispatch.is_some()
    }

    pub(crate) fn has_live_settings_send(&mut self) -> bool {
        let state = self.settings.get_mut().unwrap();
        let prompt_removed = state.awaiting_message_id.as_ref().is_some_and(|id| {
            !self
                .messages
                .iter()
                .any(|message| &message.message_id == id)
        });
        if state.dispatched || prompt_removed {
            state.awaiting_dispatch = None;
            state.awaiting_message_id = None;
        }
        if prompt_removed && self.turn_depth == 0 {
            state.turn_settings = None;
        }
        if state.browser.as_ref().is_some_and(|(id, _)| {
            self.pending_browser_message
                .as_ref()
                .is_none_or(|pending| &pending.pending_message_id != id)
        }) {
            state.browser = None;
        }
        state.awaiting_dispatch.is_some()
            || state.browser.is_some()
            || state.preparing.is_some()
            || !state.queued.is_empty()
    }

    pub(crate) fn attach_settings_dispatch(&mut self, pin: Option<SettingsPin>) {
        if let Some(pin) = pin {
            let state = self.settings.get_mut().unwrap();
            state.awaiting_message_id = self
                .messages
                .iter()
                .rev()
                .find(|message| message.role == "user")
                .map(|message| message.message_id.clone());
            state.awaiting_dispatch = Some(pin);
            state.dispatched = false;
        }
    }

    /// The appended Send's turn runs, through every continuation, with its prepared settings.
    pub(crate) fn attach_send_dispatch(&mut self, pin: SendPin) {
        self.settings.get_mut().unwrap().turn_settings = Some(pin.ordinary.clone());
        let request_id = pin.settings.request_id.clone();
        self.attach_settings_dispatch(Some(pin.settings));
        self.attach_prompt(&request_id);
    }

    /// The live thread with the running turn's pinned ordinary settings applied.
    pub fn effective_thread(&self) -> ThreadParams {
        let mut thread = self.thread.clone();
        if let Some(pinned) = self.settings.lock().unwrap().turn_settings.clone() {
            pinned.apply(&mut thread);
        }
        thread
    }

    pub(crate) fn turn_auto_enrichment_enabled(&self) -> Option<bool> {
        self.settings
            .lock()
            .unwrap()
            .turn_settings
            .as_ref()
            .map_or(self.thread.auto_enrichment_enabled, |pinned| {
                pinned.auto_enrichment_enabled
            })
    }

    pub(crate) fn knowledge_enrichment_revision(&self) -> u64 {
        let settings = self.settings.lock().unwrap();
        settings
            .auto_enrichment_only_versions
            .filter(|&(_, end)| settings.turn_settings.is_some() && end == self.trajectory_version)
            .map_or(self.trajectory_version, |(start, _)| start)
    }

    /// A Send held before its first provider request (for example by a planner pause) keeps its pin.
    pub(crate) fn end_turn_settings(&mut self) {
        let state = self.settings.get_mut().unwrap();
        if !state.dispatched
            && state.awaiting_dispatch.as_ref().is_some_and(|pin| {
                pin.caps_error.is_none() || self.runtime.state != SessionState::Error
            })
        {
            return;
        }
        self.drop_turn_settings();
    }

    /// Stop, priority preemption or a refused dispatch ends the Send's claim on its settings.
    pub(crate) fn drop_turn_settings(&mut self) {
        let state = self.settings.get_mut().unwrap();
        state.turn_settings = None;
        let changed = state.awaiting_dispatch.take().is_some_and(|pin| {
            use refact_chat_history::trajectory_snapshot::SendReceiptDisposition;
            state.sends.finish(
                &pin.request_id,
                if state.dispatched {
                    SendReceiptDisposition::Completed
                } else {
                    SendReceiptDisposition::Rejected
                },
            )
        });
        state.awaiting_message_id = None;
        state.dispatched = false;
        if changed {
            self.increment_version();
        }
    }
}

/// Ordinary settings captured for a Send before preparation. Authority fields stay live.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PinnedOrdinary {
    pub(in crate::chat) upload_consent: Option<Arc<crate::chat::attachments::UploadConsent>>,
    model: String,
    generation_baseline: Option<refact_chat_api::GenerationBaseline>,
    mode: String,
    tool_use: String,
    parallel_tool_calls: Option<bool>,
    context_tokens_cap: Option<usize>,
    include_project_info: bool,
    auto_enrichment_enabled: Option<bool>,
    code_mode_enabled: Option<bool>,
    auto_compact_enabled: Option<bool>,
    boost_reasoning: Option<bool>,
    reasoning_effort: Option<String>,
    thinking_budget: Option<usize>,
    temperature: Option<f32>,
    frequency_penalty: Option<f32>,
    max_tokens: Option<usize>,
}

impl PinnedOrdinary {
    pub(crate) fn capture(thread: &ThreadParams) -> Self {
        Self {
            upload_consent: None,
            model: thread.model.clone(),
            generation_baseline: thread.generation_baseline.clone(),
            mode: thread.mode.clone(),
            tool_use: thread.tool_use.clone(),
            parallel_tool_calls: thread.parallel_tool_calls,
            context_tokens_cap: thread.context_tokens_cap,
            include_project_info: thread.include_project_info,
            auto_enrichment_enabled: thread.auto_enrichment_enabled,
            code_mode_enabled: thread.code_mode_enabled,
            auto_compact_enabled: thread.auto_compact_enabled,
            boost_reasoning: thread.boost_reasoning,
            reasoning_effort: thread.reasoning_effort.clone(),
            thinking_budget: thread.thinking_budget,
            temperature: thread.temperature,
            frequency_penalty: thread.frequency_penalty,
            max_tokens: thread.max_tokens,
        }
    }

    pub(crate) fn apply(&self, thread: &mut ThreadParams) {
        thread.model = self.model.clone();
        thread.generation_baseline = self.generation_baseline.clone();
        thread.mode = self.mode.clone();
        thread.tool_use = self.tool_use.clone();
        thread.parallel_tool_calls = self.parallel_tool_calls;
        thread.context_tokens_cap = self.context_tokens_cap;
        thread.include_project_info = self.include_project_info;
        thread.auto_enrichment_enabled = self.auto_enrichment_enabled;
        thread.code_mode_enabled = self.code_mode_enabled;
        thread.auto_compact_enabled = self.auto_compact_enabled;
        thread.boost_reasoning = self.boost_reasoning;
        thread.reasoning_effort = self.reasoning_effort.clone();
        thread.thinking_budget = self.thinking_budget;
        thread.temperature = self.temperature;
        thread.frequency_penalty = self.frequency_penalty;
        thread.max_tokens = self.max_tokens;
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct CompressionCapFence {
    value: Option<usize>,
    pending: bool,
}

impl CompressionCapFence {
    pub(crate) fn capture(session: &ChatSession) -> Self {
        Self {
            value: session.thread.auto_compression_cap,
            pending: session.thread.auto_compression_cap_pending,
        }
    }
}

#[derive(Clone)]
pub(crate) struct SendPin {
    pub(in crate::chat) author: Option<refact_chat_api::MessageAuthor>,
    pub(in crate::chat) timing: Option<Arc<crate::chat::request_timing::RequestTiming>>,
    pub(in crate::chat) settings: SettingsPin,
    pub(in crate::chat) ordinary: Arc<PinnedOrdinary>,
    pub(in crate::chat) hook_cancellation: crate::ext::hooks_runner::PromptHookCancellation,
}

impl std::ops::Deref for SendPin {
    type Target = SettingsPin;
    fn deref(&self) -> &Self::Target {
        &self.settings
    }
}

impl SendPin {
    pub(crate) fn admit(session: &ChatSession, request_id: &str) -> Self {
        let revision = session.settings.lock().unwrap().cas.current();
        Self {
            timing: None,
            author: None,
            settings: SettingsPin {
                revision,
                request_id: request_id.to_owned(),
                compression_cap: session.compression_cap_fence(),
                caps: None,
                caps_error: None,
                model_id: String::new(),
                draft_receipt: None,
                committed_modes: None,
            },
            ordinary: Arc::new(PinnedOrdinary::capture(&session.thread)),
            hook_cancellation: Default::default(),
        }
    }

    pub(crate) fn refresh_before_preparation(
        &mut self,
        session: &ChatSession,
        caps: Result<Arc<crate::caps::CodeAssistantCaps>, crate::custom_error::ScratchError>,
    ) {
        let mut prepared = session.thread.clone();
        if let Some(receipt) = &self.settings.draft_receipt {
            let settings = session.settings.lock().unwrap();
            if receipt.thread.auto_enrichment_enabled == Some(true)
                && prepared.auto_enrichment_enabled == Some(false)
                && self.revision.checked_next() == Some(settings.cas.current())
                && settings.auto_enrichment_disabled_revision == Some(settings.cas.current())
            {
                prepared.auto_enrichment_enabled = Some(true);
            }
        }
        self.ordinary = Arc::new(PinnedOrdinary::capture(&prepared));
        self.settings.compression_cap = session.compression_cap_fence();
        let caps = self
            .settings
            .draft_receipt
            .as_ref()
            .map_or(caps, |receipt| Ok(receipt.caps.clone()));
        let resolved = caps.and_then(|caps| {
            if let Some(receipt) = &self.settings.draft_receipt {
                if !crate::chat::draft_settings::confirmed_fields_equal(&prepared, &receipt.thread) {
                    return Err(crate::custom_error::ScratchError::new(hyper::StatusCode::CONFLICT, "Draft settings changed before contacting the provider. Resolve and confirm the settings again.".into()));
                }
            }

            let model = crate::caps::resolve_chat_model(caps.clone(), &session.thread.model)
                .map_err(|error| crate::custom_error::ScratchError::new(hyper::StatusCode::BAD_REQUEST, error))?;
            if self.settings.committed_modes.as_ref().is_some_and(|modes| {
                crate::yaml_configs::customization_registry::resolve_mode_for_model(
                    &modes.registry,
                    crate::yaml_configs::customization_registry::map_legacy_mode_to_id(&prepared.mode),
                    Some(&model.base.id),
                ).is_none()
            }) {
                return Err(crate::custom_error::ScratchError::new(
                    hyper::StatusCode::CONFLICT, format!("Mode '{}' is unavailable", prepared.mode),
                ));
            }
            Ok((caps, model.base.id.clone()))
        });
        match resolved {
            Ok((caps, model_id)) => {
                self.settings.caps = Some(caps);
                self.settings.model_id = model_id;
                self.settings.caps_error = None;
            }
            Err(error) => {
                self.settings.caps = None;
                self.settings.model_id.clear();
                self.settings.caps_error = Some(error);
            }
        }
    }

    fn verify(
        &self,
        app: &AppState,
        arc: &Arc<tokio::sync::Mutex<ChatSession>>,
        session: &ChatSession,
        verify_settings: bool,
    ) -> Result<(), SettingsCheckError> {
        if self.hook_cancellation.is_cancelled() {
            return Err("send_interrupted".into());
        }
        SettingsPin::verify_scope(app, arc, session)?;
        self.settings.verify_incarnation(session)?;
        if verify_settings {
            self.settings.check_settings(session)?;
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct SettingsPin {
    pub(crate) revision: SettingsRevision,
    pub(crate) request_id: String,
    pub(crate) compression_cap: Arc<std::sync::Mutex<CompressionCapFence>>,
    pub(crate) caps: Option<Arc<crate::caps::CodeAssistantCaps>>,
    pub(crate) caps_error: Option<crate::custom_error::ScratchError>,
    pub(crate) model_id: String,
    pub(in crate::chat) draft_receipt: Option<Arc<crate::chat::draft_settings::DraftReceipt>>,
    pub(in crate::chat) committed_modes: Option<Arc<FreshChatModes>>,
}

impl SettingsPin {
    pub(crate) fn verify(
        &self,
        app: &AppState,
        arc: &Arc<tokio::sync::Mutex<ChatSession>>,
        session: &ChatSession,
    ) -> Result<(), &'static str> {
        self.check(app, arc, session)
            .map_err(SettingsCheckError::reason)
    }

    fn check(
        &self,
        app: &AppState,
        arc: &Arc<tokio::sync::Mutex<ChatSession>>,
        session: &ChatSession,
    ) -> Result<(), SettingsCheckError> {
        Self::verify_scope(app, arc, session)?;
        self.check_pinned_settings(session)
    }

    // Used under the owner guard when installing a preamble, before transport admission.
    pub(in crate::chat) fn verify_pinned_settings(
        &self,
        session: &ChatSession,
    ) -> Result<(), &'static str> {
        self.check_pinned_settings(session)
            .map_err(SettingsCheckError::reason)
    }

    fn check_pinned_settings(&self, session: &ChatSession) -> Result<(), SettingsCheckError> {
        self.verify_incarnation(session)?;
        self.check_settings(session)
    }

    fn verify_incarnation(&self, session: &ChatSession) -> Result<(), SettingsCheckError> {
        if self.committed_modes.as_ref().is_some_and(|modes| {
            modes.has_workspace != session.send_mode_project_root().is_some()
                || (modes.has_workspace
                    && Some(dunce::simplified(&modes.storage_root))
                        != session.send_mode_project_root())
                || session.thread.worktree.is_some()
        }) {
            return Err("scope_changed".into());
        }
        (session.settings.lock().unwrap().cas.current().incarnation()
            == self.revision.incarnation())
        .then_some(())
        .ok_or("scope_changed".into())
    }

    fn check_settings(&self, session: &ChatSession) -> Result<(), SettingsCheckError> {
        let cap = CompressionCapFence::capture(session);
        Ok(Self::check_compression(
            &self.compression_cap.lock().unwrap(),
            &cap,
        )?)
    }

    fn verify_scope(
        app: &AppState,
        arc: &Arc<tokio::sync::Mutex<ChatSession>>,
        session: &ChatSession,
    ) -> Result<(), SettingsCheckError> {
        Ok(Self::check_scope(app, session, || {
            app.chat.sessions.is_committed_owner(&session.chat_id, arc)
        })?)
    }

    fn check_scope(
        app: &AppState,
        session: &ChatSession,
        session_is_current: impl FnOnce() -> bool,
    ) -> Result<(), &'static str> {
        if !admission_scope_open(session) || !session_is_current() {
            return Err("scope_changed");
        }
        if app.runtime.shutdown_flag.load(Ordering::Acquire) {
            return Err("engine_stopping");
        }
        Ok(())
    }

    fn check_compression(
        pinned: &CompressionCapFence,
        current: &CompressionCapFence,
    ) -> Result<(), &'static str> {
        (pinned == current)
            .then_some(())
            .ok_or("auto_compression_cap_changed")
    }
}

pub(crate) const SETTINGS_BUSY: &str = "settings_busy";
const AUTHORITY_WAIT: Duration = Duration::from_millis(250);
enum SettingsCheckError {
    Refused(&'static str),
    Session,
}

impl From<&'static str> for SettingsCheckError {
    fn from(reason: &'static str) -> Self {
        Self::Refused(reason)
    }
}

impl SettingsCheckError {
    fn reason(self) -> &'static str {
        match self {
            Self::Refused(reason) => reason,
            _ => SETTINGS_BUSY,
        }
    }
}

pub(crate) fn verify_session_locked(
    app: &AppState,
    arc: &Arc<tokio::sync::Mutex<ChatSession>>,
    session: &ChatSession,
    pin: &SendPin,
    verify_settings: bool,
) -> Result<(), &'static str> {
    pin.verify(app, arc, session, verify_settings)
        .map_err(SettingsCheckError::reason)
}

#[derive(Clone)]
pub(crate) struct ProviderScope {
    pub(crate) app: AppState,
    pub(crate) session: Arc<tokio::sync::Mutex<ChatSession>>,
    pub(crate) pin: SettingsPin,
    pub(crate) execution_abort: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) execution_cancellation: tokio_util::sync::CancellationToken,
    pub(crate) main_request: bool,
    pub(crate) admitted: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) count_start: Option<Arc<std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>>>,
}

tokio::task_local! {
    pub(crate) static PROVIDER_SCOPE: ProviderScope;
    static CACHE_ONLY_CAPS: ();
}

pub(crate) async fn with_cache_only_caps<F: Future>(future: F) -> F::Output {
    CACHE_ONLY_CAPS.scope((), future).await
}

pub(crate) const SETTINGS_DISPATCH_REFUSED: &str =
    "Message recorded. Reply didn't start because its settings or session changed.";

pub(crate) fn guarded_claude_transport_allowed(config: &ClaudeTransportConfig) -> bool {
    let bearer = config
        .auth_token
        .as_deref()
        .filter(|value| !value.is_empty());
    let present = |value: &Option<String>| {
        value
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
    };
    match config.backend {
        ClaudeBackend::Bedrock => {
            config.aws_region.as_deref().is_some_and(|region| {
                !region.is_empty()
                    && region
                        .bytes()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
            }) && match bearer {
                Some(value) => !value.trim().is_empty(),
                None => {
                    present(&config.aws_access_key_id) && present(&config.aws_secret_access_key)
                }
            }
        }
        ClaudeBackend::Vertex => false,
        ClaudeBackend::Foundry => match bearer {
            Some(value) => !value.trim().is_empty(),
            None => present(&config.api_key),
        },
        ClaudeBackend::Oauth | ClaudeBackend::Anthropic | ClaudeBackend::Custom => true,
    }
}

impl ProviderScope {
    pub(crate) fn commit_admission_locked(&self, session: &mut ChatSession) {
        if self.admitted.load(Ordering::Acquire) {
            return;
        }
        if self.main_request {
            self.admitted.store(true, Ordering::Release);
            let settings = session.settings.get_mut().unwrap();
            settings.dispatched = true;
            settings.prompt.note_reached_model();
        }
        if let Some(sender) = self
            .count_start
            .as_ref()
            .and_then(|signal| signal.lock().unwrap().take())
        {
            let _ = sender.send(());
        }
    }

    fn check_execution(&self, session: &ChatSession) -> Result<(), LlmStreamError> {
        if self.execution_abort.load(Ordering::Acquire)
            || session.user_interrupt_flag.load(Ordering::Acquire)
            || !Arc::ptr_eq(&self.execution_abort, &session.execution_abort)
        {
            return Err(crate::chat::stream_core::ABORT_ERROR_MESSAGE
                .to_owned()
                .into());
        }
        Ok(())
    }

    fn verify_pending_locked(&self, session: &ChatSession) -> Result<(), SettingsCheckError> {
        let result = self.pin.check(&self.app, &self.session, session);
        let is_current = {
            let state = session.settings.lock().unwrap();
            let matches_pin = state.awaiting_dispatch.as_ref().is_some_and(|current| {
                Arc::ptr_eq(&current.compression_cap, &self.pin.compression_cap)
            });
            matches_pin
                && state.awaiting_message_id.as_ref().is_none_or(|id| {
                    session
                        .messages
                        .iter()
                        .rev()
                        .find(|message| message.role == "user")
                        .is_some_and(|message| &message.message_id == id)
                })
        };
        result.and(if is_current {
            Ok(())
        } else {
            Err("prompt_changed".into())
        })
    }

    pub(crate) async fn lock_for_boundary(
        &self,
        retry: bool,
        admit: bool,
    ) -> Result<tokio::sync::MutexGuard<'_, ChatSession>, LlmStreamError> {
        let interrupted =
            || LlmStreamError::from(crate::chat::stream_core::ABORT_ERROR_MESSAGE.to_owned());
        let refused = |error: SettingsCheckError| {
            tracing::debug!(
                reason = error.reason(),
                "pre-dispatch authority check refused reply"
            );
            LlmStreamError::from(SETTINGS_DISPATCH_REFUSED.to_owned())
        };
        if self.execution_abort.load(Ordering::Acquire) {
            return Err(interrupted());
        }
        if self.app.runtime.shutdown_flag.load(Ordering::Acquire) {
            return Err(refused("engine_stopping".into()));
        }
        let session = match self.session.try_lock() {
            Ok(session) => session,
            Err(_) => tokio::select! {
                biased;
                _ = self.execution_cancellation.cancelled() => return Err(interrupted()),
                _ = self.app.gcx.shutdown.cancelled() => return Err(refused("engine_stopping".into())),
                _ = tokio::time::sleep(AUTHORITY_WAIT) => return Err(refused(SettingsCheckError::Session)),
                session = self.session.lock() => session,
            },
        };
        self.check_execution(&session)?;
        if self.app.runtime.shutdown_flag.load(Ordering::Acquire) {
            return Err(refused("engine_stopping".into()));
        }
        if retry || !self.admitted.load(Ordering::Acquire) {
            self.verify_pending_locked(&session).map_err(refused)?;
        } else if admit {
            SettingsPin::verify_scope(&self.app, &self.session, &session)
                .and_then(|()| self.pin.verify_incarnation(&session))
                .map_err(refused)?;
        }
        Ok(session)
    }

    pub(crate) fn resolve_compression_cap_locked(
        &self,
        arc: &Arc<tokio::sync::Mutex<ChatSession>>,
        session: &mut ChatSession,
        resolved_model_id: &str,
        model_window: usize,
    ) -> Result<bool, LlmStreamError> {
        if !Arc::ptr_eq(arc, &self.session) {
            return Err(SETTINGS_DISPATCH_REFUSED.to_owned().into());
        }
        self.check_execution(session)?;
        if self.admitted.load(Ordering::Acquire) {
            return Ok(false);
        }
        if resolved_model_id != self.pin.model_id {
            return Err(SETTINGS_DISPATCH_REFUSED.to_owned().into());
        }
        let before = CompressionCapFence::capture(session);
        let changed = session
            .thread
            .resolve_pending_compression_cap(Some(model_window));
        if changed {
            let after = CompressionCapFence::capture(session);
            *self.pin.compression_cap.lock().unwrap() = after.clone();
            session
                .settings
                .get_mut()
                .unwrap()
                .refresh_resolved_compression(&before, &after);
        }
        Ok(changed)
    }
}

async fn provider_boundary(
    admit: bool,
    retry: bool,
    check: impl FnOnce(Option<&mut ChatSession>) -> Result<(), LlmStreamError>,
) -> Result<(), LlmStreamError> {
    let Ok(scope) = PROVIDER_SCOPE.try_with(Clone::clone) else {
        return check(None);
    };
    let mut session = scope.lock_for_boundary(retry, admit).await?;
    check(Some(&mut session))?;
    if admit {
        scope.commit_admission_locked(&mut session);
    }
    Ok(())
}

pub(crate) async fn verify_provider_request() -> Result<(), LlmStreamError> {
    provider_boundary(false, false, |_| Ok(())).await
}

pub(crate) async fn verify_provider_retry() -> Result<(), LlmStreamError> {
    provider_boundary(false, true, |_| Ok(())).await
}

#[cfg(test)]
pub(crate) async fn admit_provider_request_checked(
    retry: bool,
    check: impl FnOnce() -> Result<(), LlmStreamError>,
) -> Result<(), LlmStreamError> {
    admit_provider_request_with_session_check(retry, |_| check()).await
}

#[cfg(test)]
pub(crate) async fn admit_provider_request_with_session_check(
    retry: bool,
    check: impl FnOnce(Option<&mut ChatSession>) -> Result<(), LlmStreamError>,
) -> Result<(), LlmStreamError> {
    provider_boundary(true, retry, check).await
}

pub(crate) fn provider_committed_modes(
    gcx: &Arc<crate::global_context::GlobalContext>,
) -> Option<Arc<FreshChatModes>> {
    PROVIDER_SCOPE
        .try_with(|scope| {
            Arc::ptr_eq(&scope.app.gcx, gcx)
                .then(|| scope.pin.committed_modes.clone())
                .flatten()
        })
        .ok()
        .flatten()
}

pub(crate) fn capture_provider_scope() -> Option<ProviderScope> {
    PROVIDER_SCOPE.try_with(Clone::clone).ok()
}

pub(crate) async fn published_caps(
    gcx: &crate::global_context::GlobalContext,
) -> Result<Arc<crate::caps::CodeAssistantCaps>, crate::custom_error::ScratchError> {
    published_caps_with_authority(gcx)
        .await
        .map(|(caps, _)| caps)
}

pub(crate) async fn published_caps_with_authority(
    gcx: &crate::global_context::GlobalContext,
) -> Result<
    (
        Arc<crate::caps::CodeAssistantCaps>,
        Arc<crate::global_context::PublishedChatCaps>,
    ),
    crate::custom_error::ScratchError,
> {
    if let Some(scope) = capture_provider_scope().filter(|scope| std::ptr::eq(gcx, &*scope.app.gcx))
    {
        if let Some(receipt) = &scope.pin.draft_receipt {
            // The selected model's authority is the one the receipt was resolved under, and
            // only for the account it was resolved under.
            if !receipt.account_current(&gcx.provider_dispatch_authority) {
                return Err(crate::custom_error::ScratchError::new(
                    hyper::StatusCode::CONFLICT,
                    SETTINGS_DISPATCH_REFUSED.into(),
                ));
            }
            return Ok((receipt.caps.clone(), receipt.published.clone()));
        }
    }
    let published = gcx.published_chat_caps.load();
    published
        .as_ref()
        .map(|published| (published.caps.clone(), published.clone()))
        .ok_or_else(|| {
            crate::custom_error::ScratchError::new(
                hyper::StatusCode::SERVICE_UNAVAILABLE,
                "Model capabilities are not available yet".into(),
            )
        })
}

pub(crate) async fn scoped_cached_caps(
    gcx: &Arc<crate::global_context::GlobalContext>,
) -> Option<Result<Arc<crate::caps::CodeAssistantCaps>, crate::custom_error::ScratchError>> {
    let Some(scope) = capture_provider_scope().filter(|scope| Arc::ptr_eq(gcx, &scope.app.gcx))
    else {
        return if CACHE_ONLY_CAPS.try_with(|_| ()).is_ok() {
            Some(published_caps(gcx).await)
        } else {
            None
        };
    };
    if let Some(error) = scope.pin.caps_error {
        return Some(Err(error));
    }
    Some(match verify_provider_request().await {
        Ok(()) => match scope.pin.caps {
            Some(caps) => Ok(caps),
            None => published_caps(gcx).await,
        },
        Err(error) => Err(crate::custom_error::ScratchError::new(
            hyper::StatusCode::CONFLICT,
            error.message,
        )),
    })
}

pub(crate) async fn with_provider_scope<F: Future>(
    scope: Option<ProviderScope>,
    future: F,
) -> F::Output {
    match scope {
        Some(scope) => PROVIDER_SCOPE.scope(scope, future).await,
        None => future.await,
    }
}

pub(crate) fn stop_after_settings_refusal(session: &mut ChatSession) {
    use crate::chat::notifications::{DeliveryState, RecoveryCode};
    let delivered = session.settings.get_mut().unwrap().dispatched;
    session.finish_recoverable_reply(
        RecoveryCode::AuthorityChanged,
        if delivered {
            DeliveryState::PossiblyDelivered
        } else {
            DeliveryState::KnownUnsent
        },
        SETTINGS_DISPATCH_REFUSED,
    );
}

pub(crate) fn project_thread_event(session: &ChatSession, params: &mut Value) {
    let revision = session.settings_revision();
    if let Some(fields) = params.as_object_mut() {
        let Value::Object(sampling) = sampling(&session.thread) else {
            unreachable!()
        };
        for (key, value) in sampling {
            if let Some(field) = fields.get_mut(&key) {
                *field = value;
            }
        }
        fields.insert("settings_revision".into(), json!(revision));
    }
}

pub(super) fn normalize_mutation(
    request: &SettingsMutationRequest,
) -> Result<SettingsMutation, PatchError> {
    Ok(SettingsMutation::new(
        request.mutation_id,
        request.expected_revision,
        OrdinaryPatch::normalize(&request.patch)?,
    ))
}

/// Chats that may still accept a settings mutation or a Send pin; never the ordinary-only scope.
pub(in crate::chat) fn admission_scope_open(session: &ChatSession) -> bool {
    !session.closed && session.external_reload_pending.is_none()
}

/// Effects of an ordinary patch resolved off-lock against the captured revision.
#[derive(Clone)]
pub(crate) struct StagedSettings {
    pub(crate) base: SettingsRevision,
    pub(crate) model: Option<StagedModel>,
    pub(crate) mode: Option<StagedMode>,
}

#[derive(Clone)]
pub(crate) struct StagedModel {
    id: String,
    capabilities: Value,
    effective_project_root: Option<std::path::PathBuf>,
    baseline: Option<refact_chat_api::GenerationBaseline>,
}

#[derive(Clone)]
pub(crate) struct StagedMode {
    pub(crate) from: String,
    pub(crate) to: String,
    pub(crate) include_project_info: Option<bool>,
    pub(crate) auto_approve_editing_tools: Option<bool>,
    pub(crate) auto_approve_dangerous_commands: Option<bool>,
    pub(crate) diff: Value,
    pub(crate) plan: Option<String>,
}

pub(crate) enum StageError {
    Conflict(&'static str),
}

impl StagedSettings {
    pub(crate) fn caps_are_current(
        &self,
        gcx: &crate::global_context::GlobalContext,
        effective_root: Option<&std::path::Path>,
    ) -> bool {
        self.model.as_ref().is_none_or(|model| {
            effective_root == model.effective_project_root.as_deref()
                && gcx
                    .published_chat_caps
                    .load()
                    .as_ref()
                    .is_some_and(|published| {
                        crate::chat::draft_settings::resolve_model(&published.caps, &model.id)
                            .is_some_and(|record| {
                                crate::chat::draft_settings::capabilities(&record)
                                    == model.capabilities
                            })
                    })
        })
    }

    fn apply_thread(&self, thread: &mut ThreadParams, patch: &OrdinaryPatch) -> bool {
        let before = serde_json::to_value(&*thread).ok();
        let old_mode = thread.mode.clone();
        if let Some(baseline) = self
            .model
            .as_ref()
            .and_then(|model| model.baseline.as_ref())
        {
            crate::chat::draft_settings::clear_generation_overrides(thread);
            thread.generation_baseline = Some(baseline.clone());
        }
        apply_ordinary_patch(thread, patch);
        if let Some(mode) = self
            .mode
            .as_ref()
            .filter(|mode| old_mode == mode.from && thread.mode == mode.to && mode.from != mode.to)
        {
            for (field, value) in [
                (&mut thread.include_project_info, mode.include_project_info),
                (
                    &mut thread.auto_approve_editing_tools,
                    mode.auto_approve_editing_tools,
                ),
                (
                    &mut thread.auto_approve_dangerous_commands,
                    mode.auto_approve_dangerous_commands,
                ),
            ] {
                if let Some(value) = value {
                    *field = value;
                }
            }
        }
        before.is_none() || serde_json::to_value(&*thread).ok() != before
    }
}

/// Resolve the proposed model and mode transition outside the chat lock.
pub(crate) async fn stage_settings(
    app: &AppState,
    session_arc: &Arc<tokio::sync::Mutex<ChatSession>>,
    patch: Option<&OrdinaryPatch>,
    require_model: bool,
) -> Result<StagedSettings, StageError> {
    let (base, model, mode, include_project_info, task_meta, has_goal, thread, binding) = {
        let session = session_arc.lock().await;
        // Staging offers the modes of the scope that governs this chat's turns.
        let binding = crate::yaml_configs::mode_scope::ScopeBinding::of(&session);
        (
            session.settings_revision(),
            session.thread.model.clone(),
            session.thread.mode.clone(),
            session.thread.include_project_info,
            session.thread.task_meta.clone(),
            session.goal.is_some(),
            session.thread.clone(),
            binding,
        )
    };
    let scope = binding.resolve(&app.gcx);
    let proposed_model = patch
        .and_then(OrdinaryPatch::model)
        .unwrap_or(&model)
        .to_owned();
    let staged_model = if require_model || patch.and_then(OrdinaryPatch::model).is_some() {
        let published = app
            .gcx
            .published_chat_caps
            .load_full()
            .ok_or(StageError::Conflict("model_unavailable"))?;
        let folders = app
            .gcx
            .documents_state
            .workspace_folders
            .lock()
            .unwrap()
            .clone();
        let cache_dir = app.gcx.cache_dir.clone();
        let project_root = tokio::task::spawn_blocking(move || {
            crate::files_correction::project_dirs_for_unscoped_paths(&cache_dir, &folders)
                .into_iter()
                .next()
        })
        .await
        .map_err(|_| StageError::Conflict("model_unavailable"))?;
        let defaults = published
            .project_defaults_for(project_root.as_deref())
            .await;
        let caps = published.for_project(&defaults);
        let resolved = if require_model {
            crate::chat::draft_settings::resolve_model(&caps, &proposed_model)
                .ok_or(StageError::Conflict("model_unavailable"))?
        } else {
            crate::caps::resolve_chat_model(caps.clone(), &proposed_model)
                .map_err(|_| StageError::Conflict("model_unavailable"))?
        };
        if let Some(patch) = patch.filter(|patch| patch.selects_codex_mode()) {
            let mut proposed = thread.clone();
            apply_ordinary_patch(&mut proposed, patch);
            crate::chat::codex_modes::validate(&proposed, &resolved)
                .map_err(|_| StageError::Conflict("reasoning_mode_unavailable"))?;
        }
        let baseline = if require_model
            && model != proposed_model
            && crate::chat::draft_settings::ordinary_thread(&thread)
        {
            let mut proposed = thread;
            crate::chat::draft_settings::clear_generation_overrides(&mut proposed);
            if let Some(patch) = patch {
                apply_ordinary_patch(&mut proposed, patch);
            }
            proposed.generation_baseline = Some(crate::chat::draft_settings::capture_baseline(
                &caps, &proposed, &resolved,
            ));
            crate::chat::draft_settings::effective_sampling(&caps, &proposed, &resolved)
                .map_err(|_| StageError::Conflict("draft_settings_limits"))?;
            proposed.generation_baseline
        } else {
            None
        };
        Some(StagedModel {
            id: resolved.base.id.clone(),
            capabilities: crate::chat::draft_settings::capabilities(&resolved),
            effective_project_root: project_root,
            baseline,
        })
    } else {
        None
    };
    let mode = match patch.and_then(OrdinaryPatch::mode).filter(|to| *to != mode) {
        None => None,
        Some(to) => {
            let model = (!proposed_model.is_empty()).then_some(proposed_model.as_str());
            let to_config =
                crate::yaml_configs::mode_scope::committed_mode_config(&app.gcx, &scope, to, model)
                    .await
                    .ok_or(StageError::Conflict("mode_unavailable"))?;
            let from_config = crate::yaml_configs::mode_scope::committed_mode_config(
                &app.gcx, &scope, &mode, model,
            )
            .await;
            let diff = match &from_config {
                Some(from) => crate::chat::queue::mode_switch_diff(from, &to_config),
                None => json!({"resolved": false}),
            };
            let template = to_config.plan_template.trim();
            let plan = if has_goal && !template.is_empty() {
                let rendered = crate::chat::prompts::render_mode_plan_template(
                    app.clone(),
                    template,
                    &to_config.title,
                    to_config
                        .thread_defaults
                        .include_project_info
                        .or_else(|| patch.and_then(OrdinaryPatch::include_project_info))
                        .unwrap_or(include_project_info),
                    &task_meta,
                )
                .await;
                Some(rendered.trim().to_owned()).filter(|plan| !plan.is_empty())
            } else {
                None
            };
            let defaults = &to_config.thread_defaults;
            Some(StagedMode {
                from: mode,
                to: to.to_owned(),
                include_project_info: defaults.include_project_info,
                auto_approve_editing_tools: defaults.auto_approve_editing_tools,
                auto_approve_dangerous_commands: defaults.auto_approve_dangerous_commands,
                diff,
                plan,
            })
        }
    };
    Ok(StagedSettings {
        base,
        model: staged_model,
        mode,
    })
}

/// A Send that passed admission. Only admission code constructs it; the queue runs no Send without one.
pub(crate) struct AdmittedSend {
    request: crate::chat::types::CommandRequest,
    pin: SendPin,
    digest: [u8; 32],
}

impl AdmittedSend {
    pub(super) fn new(
        request: crate::chat::types::CommandRequest,
        mut pin: SendPin,
        digest: [u8; 32],
    ) -> Self {
        debug_assert!(matches!(
            request.command,
            crate::chat::types::ChatCommand::UserMessage { .. }
        ));
        debug_assert_eq!(request.client_request_id, pin.request_id);
        pin.author.clone_from(&request.author);
        Self {
            request,
            pin,
            digest,
        }
    }

    pub(crate) fn into_parts(self) -> (crate::chat::types::CommandRequest, SendPin, [u8; 32]) {
        (self.request, self.pin, self.digest)
    }
}

struct AppliedEffects {
    old_model: String,
    old_mode: String,
}

fn begin_effects(session: &ChatSession) -> AppliedEffects {
    AppliedEffects {
        old_model: session.thread.model.clone(),
        old_mode: session.thread.mode.clone(),
    }
}

/// Session-level effects of an applied ordinary patch, matching the validated SetParams semantics.
fn finish_effects(
    session: &mut ChatSession,
    before: AppliedEffects,
    patch: &OrdinaryPatch,
    staged: &StagedSettings,
    outcome: &MutationOutcome,
) {
    if !matches!(outcome.status, MutationStatus::Applied { .. }) {
        return;
    }
    if !matches!(
        outcome.status,
        MutationStatus::Applied {
            changed: true
        }
    ) {
        if patch.as_json().get("code_mode_enabled").is_some() {
            publish_locked(session, json!({"code_mode_enabled": true}), false);
        }
        return;
    }
    let model_changed = session.thread.model != before.old_model;
    let mode_changed = session.thread.mode != before.old_mode;
    if model_changed || mode_changed {
        session.release_turn_only_state();
    }
    let mut params = patch.as_json();
    if let Some(value) = params.get_mut("code_mode_enabled") {
        *value = json!(true);
    }
    if model_changed
        && staged
            .model
            .as_ref()
            .is_some_and(|model| model.baseline.is_some())
    {
        if let (Some(params), Value::Object(sampling)) =
            (params.as_object_mut(), sampling(&session.thread))
        {
            params.extend(sampling);
        }
    }
    if mode_changed {
        if let Some(fields) = params.as_object_mut() {
            fields.insert("mode".into(), json!(session.thread.mode));
            fields.insert(
                "include_project_info".into(),
                json!(session.thread.include_project_info),
            );
            fields.insert(
                "auto_approve_editing_tools".into(),
                json!(session.thread.auto_approve_editing_tools),
            );
            fields.insert(
                "auto_approve_dangerous_commands".into(),
                json!(session.thread.auto_approve_dangerous_commands),
            );
        }
    }
    let auto_enrichment_only = params
        .as_object()
        .is_some_and(|fields| fields.len() == 1 && fields.contains_key("auto_enrichment_enabled"));
    let previous_version = session.trajectory_version;
    publish_locked(session, params, true);
    if auto_enrichment_only {
        let end = session.trajectory_version;
        let settings = session.settings.get_mut().unwrap();
        let start = settings
            .auto_enrichment_only_versions
            .filter(|&(_, previous_end)| previous_end == previous_version)
            .map_or(previous_version, |(start, _)| start);
        settings.auto_enrichment_only_versions = Some((start, end));
        if session.thread.auto_enrichment_enabled == Some(false) {
            settings.auto_enrichment_disabled_revision = Some(outcome.result_revision);
        }
    }
    if let Some(mode) = staged
        .mode
        .as_ref()
        .filter(|mode| mode_changed && mode.to == session.thread.mode)
    {
        session.add_message(
            refact_chat_api::internal_roles::mode_switch_event_with_diff(
                "chat.session",
                &before.old_mode,
                &session.thread.mode,
                None,
                mode.diff.clone(),
            ),
        );
        if let Some(plan) = mode.plan.as_deref().filter(|_| {
            session.goal.is_some()
                && session
                    .try_accepted_control_projection()
                    .is_ok_and(|projection| {
                        crate::chat::goal_role::current_goal_plan(
                            &projection.messages,
                            crate::runtime_settings::plan_projection_limits(),
                            false,
                        )
                        .is_none()
                    })
        }) {
            let mode_id = session.thread.mode.clone();
            session.install_plan(&mode_id, plan);
        }
    }
}

fn settings_event(outcome: &MutationOutcome) -> SendEvent {
    SendEvent::SettingsApplied {
        mutation_id: outcome.mutation_id,
        status: match outcome.status {
            MutationStatus::Applied {
                ..
            } => SettingsMutationStatus::Applied,
            MutationStatus::Replayed => SettingsMutationStatus::Replayed,
        },
        result_revision: outcome.result_revision,
        current_revision: outcome.current_revision,
        changed: matches!(
            outcome.status,
            MutationStatus::Applied {
                changed: true
            }
        ),
    }
}

pub(super) struct PreparedSettingsCommit {
    before: AppliedEffects,
    thread: ThreadParams,
    changed: bool,
    messages: Option<Vec<ChatMessage>>,
}

impl PreparedSettingsCommit {
    pub(super) fn new(
        session: &ChatSession,
        mutation: &SettingsMutation,
        staged: &StagedSettings,
    ) -> Self {
        let before = begin_effects(session);
        let mut thread = session.thread.clone();
        let changed = staged.apply_thread(&mut thread, mutation.patch());
        let messages = (changed && thread.model != before.old_model).then(|| {
            let mut messages = session.messages.clone();
            crate::chat::trajectory_ops::sanitize_messages_for_model_switch(&mut messages);
            messages
        });
        Self {
            before,
            thread,
            changed,
            messages,
        }
    }

    pub(super) fn commit(
        &mut self,
        session: &mut ChatSession,
        mutation: &SettingsMutation,
    ) -> Result<MutationOutcome, SettingsConflict> {
        let state = session.settings.get_mut().unwrap();
        let outcome =
            state
                .cas
                .apply_standalone_with(&mut session.thread, mutation, |thread, _| {
                    std::mem::swap(thread, &mut self.thread);
                    self.changed
                })?;
        if matches!(
            outcome.status,
            MutationStatus::Applied {
                changed: true
            }
        ) {
            if let Some(messages) = &mut self.messages {
                std::mem::swap(&mut session.messages, messages);
            }
        }
        Ok(outcome)
    }

    pub(super) fn finish(
        self,
        session: &mut ChatSession,
        mutation: &SettingsMutation,
        staged: &StagedSettings,
        outcome: &MutationOutcome,
    ) {
        session
            .settings
            .get_mut()
            .unwrap()
            .observe_cas_application(&session.thread);
        finish_effects(session, self.before, mutation.patch(), staged, outcome);
        session.publish_send_event(settings_event(outcome));
    }
}

pub(super) fn apply_versioned_locked(
    session: &mut ChatSession,
    mutation: &SettingsMutation,
    staged: &StagedSettings,
) -> Result<MutationOutcome, SettingsConflict> {
    session.settings_revision();
    let mut prepared = PreparedSettingsCommit::new(session, mutation, staged);
    let outcome = prepared.commit(session, mutation)?;
    prepared.finish(session, mutation, staged, &outcome);
    Ok(outcome)
}

pub(super) fn reject_settings_locked(
    session: &mut ChatSession,
    mutation_id: Option<refact_chat_api::versioned_settings::SettingsMutationId>,
    request_id: Option<&str>,
    reason: &str,
    phase: &str,
) {
    let current_revision = session.settings_revision();
    session.publish_send_event(SendEvent::SettingsRejected {
        mutation_id,
        request_id: request_id.map(str::to_owned),
        reason: reason.to_owned(),
        current_revision,
        phase: phase.to_owned(),
    });
}

pub(super) fn mutation_payload(outcome: MutationOutcome) -> Value {
    let status = match outcome.status {
        MutationStatus::Applied {
            ..
        } => "applied",
        MutationStatus::Replayed => "replayed",
    };
    json!({
        "status": status,
        "mutation_id": outcome.mutation_id,
        "result_revision": outcome.result_revision,
        "current_revision": outcome.current_revision,
    })
}

pub(crate) fn conflict_payload(
    reason: &str,
    current_revision: SettingsRevision,
    phase: &str,
) -> Value {
    json!({
        "code": "settings_conflict",
        "reason": reason,
        "current_revision": current_revision,
        "phase": phase,
        "error": "Chat settings changed. Refresh the settings before sending again.",
    })
}

pub(super) fn conflict_reason(error: SettingsConflict) -> &'static str {
    match error {
        SettingsConflict::WrongIncarnation => "wrong_incarnation",
        SettingsConflict::StaleRevision => "stale_revision",
        SettingsConflict::MutationIdMismatch => "mutation_id_mismatch",
        SettingsConflict::MutationCapacity => "mutation_capacity",
        SettingsConflict::RevisionExhausted => "revision_exhausted",
    }
}

pub(super) fn publish_locked(session: &mut ChatSession, params: Value, changed: bool) {
    session.emit(ChatEvent::ThreadUpdated {
        params,
    });
    if changed {
        session.increment_version();
        session.touch();
    }
}

pub(super) fn ack_locked(session: &mut ChatSession, request_id: String) {
    session.remember_accepted_request(&request_id);
    session.emit(ChatEvent::Ack {
        client_request_id: request_id,
        accepted: true,
        result: Some(json!({"applied": true})),
    });
}

/// Installs a loopback-only fixture model as the default chat model unless caps already exist.
#[cfg(any(test, feature = "test-support"))]
pub async fn install_test_send_caps(app: &AppState) -> String {
    if let Some(caps) = app.gcx.caps_state.read().await.caps.clone() {
        if let Ok(model) = crate::caps::resolve_chat_model(caps, "") {
            return model.base.id.clone();
        }
    }
    let model_id = "test/send-fixture";
    let mut caps = crate::caps::CodeAssistantCaps::default();
    caps.chat_models.insert(
        model_id.into(),
        Arc::new(crate::caps::ChatModelRecord {
            base: crate::caps::BaseModelRecord {
                id: model_id.into(),
                name: "send-fixture".into(),
                endpoint: "http://127.0.0.1:1/v1/chat/completions".into(),
                wire_format: crate::llm::WireFormat::OpenaiChatCompletions,
                tokenizer: "fake".into(),
                n_ctx: 8192,
                ..Default::default()
            },
            ..Default::default()
        }),
    );
    caps.defaults.chat_default_model = model_id.into();
    crate::global_context::tests::install_stamped_caps(
        &app.gcx,
        Arc::new(caps),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .await;
    model_id.into()
}

/// A queued Send placeholder for tests; it is runnable only through `enqueue_*_test_send`.
#[cfg(any(test, feature = "test-support"))]
pub fn queued_user_message(request_id: &str, fields: Value) -> crate::chat::types::CommandRequest {
    let list = |name: &str| -> Vec<Value> {
        fields
            .get(name)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    crate::chat::types::CommandRequest {
        author: None,
        native_approval_guard: None,
        supervision_guard: None,
        client_request_id: request_id.into(),
        priority: fields
            .get("priority")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        command: crate::chat::types::ChatCommand::UserMessage {
            content: fields.get("content").cloned().unwrap_or(Value::Null),
            attachments: list("attachments"),
            context_files: list("context_files"),
            suppress_auto_enrichment: fields
                .get("suppress_auto_enrichment")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            client_message_id: fields
                .get("client_message_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
            app_context_ids: list("app_context_ids")
                .into_iter()
                .filter_map(|id| id.as_str().map(str::to_owned))
                .collect(),
        },
    }
}

/// Builds a queued command for tests from its wire-shaped JSON, including the queued Send placeholder.
#[cfg(any(test, feature = "test-support"))]
pub fn test_command_request(
    request_id: &str,
    command: Value,
) -> crate::chat::types::CommandRequest {
    if command.get("type").and_then(Value::as_str) == Some("user_message") {
        return queued_user_message(request_id, command);
    }
    let mut request = command;
    request["client_request_id"] = json!(request_id);
    serde_json::from_value(request).unwrap()
}

#[cfg(test)]
fn admit_test_send(
    session: &mut ChatSession,
    caps: Arc<crate::caps::CodeAssistantCaps>,
    request: crate::chat::types::CommandRequest,
) {
    let model_id = crate::caps::resolve_chat_model(caps.clone(), &session.thread.model)
        .map(|model| model.base.id.clone())
        .unwrap_or_default();
    let pin = SendPin {
        author: None,
        timing: None,
        settings: SettingsPin {
            revision: session.settings_revision(),
            request_id: request.client_request_id.clone(),
            compression_cap: session.compression_cap_fence(),
            caps: Some(caps),
            caps_error: None,
            model_id,
            draft_receipt: None,
            committed_modes: None,
        },
        ordinary: Arc::new(PinnedOrdinary::capture(&session.thread)),
        hook_cancellation: Default::default(),
    };
    session.enqueue_admitted_send(AdmittedSend::new(request, pin, [0; 32]));
}

/// Queues an admitted Send whose pin never verifies against a live provider configuration.
#[cfg(test)]
pub(crate) fn enqueue_test_send(
    session: &mut ChatSession,
    request: crate::chat::types::CommandRequest,
) {
    admit_test_send(session, Arc::new(Default::default()), request);
}

/// Queues an admitted Send pinned to the app's current fixture caps and settings revision.
#[cfg(test)]
pub(crate) async fn enqueue_live_test_send(
    app: &AppState,
    session_arc: &Arc<tokio::sync::Mutex<ChatSession>>,
    request: crate::chat::types::CommandRequest,
) {
    install_test_send_caps(app).await;
    let caps = app.gcx.caps_state.read().await.caps.clone().unwrap();
    admit_test_send(&mut *session_arc.lock().await, caps, request);
}

#[cfg(test)]
#[tokio::test]
async fn checked_provider_admission_requires_success_before_dispatch() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let app = AppState::from_gcx(gcx).await;
    let chat_id = "checked-provider-admission";
    let mut session = ChatSession::new(chat_id.into());
    let caps = Arc::new(crate::caps::CodeAssistantCaps::default());
    crate::global_context::tests::install_stamped_caps(
        &app.gcx,
        caps.clone(),
        std::time::UNIX_EPOCH.elapsed().unwrap().as_secs(),
    )
    .await;
    let pin = SettingsPin {
        revision: session.settings_revision(),
        request_id: "send".into(),
        compression_cap: session.compression_cap_fence(),
        caps: Some(caps),
        caps_error: None,
        model_id: session.thread.model.clone(),
        draft_receipt: None,
        committed_modes: None,
    };
    session.attach_settings_dispatch(Some(pin.clone()));
    let execution_abort = session.execution_abort.clone();
    let execution_cancellation = session.execution_cancellation.clone();
    let session = Arc::new(tokio::sync::Mutex::new(session));
    app.chat
        .sessions
        .write()
        .await
        .insert(chat_id.into(), session.clone());
    let (send, mut count) = tokio::sync::oneshot::channel();
    let scope = ProviderScope {
        app,
        session: session.clone(),
        pin,
        execution_abort,
        execution_cancellation,
        main_request: true,
        admitted: Default::default(),
        count_start: Some(Arc::new(std::sync::Mutex::new(Some(send)))),
    };
    with_provider_scope(Some(scope.clone()), async {
        let refuse = || Err("request fence rejected".to_owned().into());
        let error = admit_provider_request_checked(false, || {
            assert!(session.try_lock().is_err());
            refuse()
        })
        .await
        .unwrap_err();
        assert_eq!(error.message, "request fence rejected");
        assert!(!scope.admitted.load(Ordering::Acquire));
        assert!(!session.lock().await.settings.get_mut().unwrap().dispatched);
        assert_eq!(
            count.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );

        admit_provider_request_checked(false, || Ok(()))
            .await
            .unwrap();
        assert!(scope.admitted.load(Ordering::Acquire));
        assert!(session.lock().await.settings.get_mut().unwrap().dispatched);
        assert_eq!(count.try_recv(), Ok(()));

        let error = admit_provider_request_checked(true, refuse)
            .await
            .unwrap_err();
        assert_eq!(error.message, "request fence rejected");
        session
            .lock()
            .await
            .settings
            .get_mut()
            .unwrap()
            .awaiting_dispatch = None;
        let error =
            admit_provider_request_checked(true, || panic!("retry pin must be verified first"))
                .await
                .unwrap_err();
        assert_eq!(error.message, SETTINGS_DISPATCH_REFUSED);
        let error = admit_provider_request_checked(false, refuse)
            .await
            .unwrap_err();
        assert_eq!(error.message, "request fence rejected");

        scope.app.chat.sessions.write().await.insert(
            chat_id.into(),
            Arc::new(tokio::sync::Mutex::new(ChatSession::new(chat_id.into()))),
        );
        let error =
            admit_provider_request_checked(false, || panic!("session must be current first"))
                .await
                .unwrap_err();
        assert_eq!(error.message, SETTINGS_DISPATCH_REFUSED);
    })
    .await;
}

#[cfg(test)]
#[tokio::test]
async fn checked_provider_admission_runs_without_scope() {
    for retry in [false, true] {
        let error =
            admit_provider_request_checked(retry, || Err("unscoped refusal".to_owned().into()))
                .await
                .unwrap_err();
        assert_eq!(error.message, "unscoped refusal");
    }
}

#[cfg(test)]
#[path = "instant_settings/tests.rs"]
mod tests;
