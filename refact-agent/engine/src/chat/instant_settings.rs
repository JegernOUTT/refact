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
use crate::chat::stream_core::LlmStreamError;
use crate::chat::types::{ChatEvent, ChatSession, SessionState, ThreadParams};
use crate::chat::versioned_settings::{
    apply_ordinary_patch, MutationOutcome, MutationStatus, OrdinaryPatch, PatchError, SettingsCas,
    SettingsConflict, SendAdmission, SendSettings, SettingsMutation,
};

pub(crate) struct SettingsState {
    pub(crate) cas: SettingsCas,
    observed: Option<Value>,
    compression_cap_intent: u64,
    pub(crate) queued: HashMap<String, SendPin>,
    preparing: Option<(String, SendPin)>,
    pub(crate) browser: Option<(String, SendPin)>,
    pub(crate) awaiting_dispatch: Option<SettingsPin>,
    pub(crate) dispatched: bool,
    pub(crate) awaiting_message_id: Option<String>,
    pub(crate) sends: crate::chat::send_events::SendLedger,
    pub(crate) turn_settings: Option<Arc<PinnedOrdinary>>,
    auto_enrichment_only_versions: Option<(u64, u64)>,
}

impl Default for SettingsState {
    fn default() -> Self {
        Self {
            cas: SettingsCas::new(SettingsIncarnation::fresh()),
            observed: None,
            compression_cap_intent: 0,
            queued: HashMap::new(),
            preparing: None,
            browser: None,
            awaiting_dispatch: None,
            dispatched: false,
            awaiting_message_id: None,
            sends: Default::default(),
            turn_settings: None,
            auto_enrichment_only_versions: None,
        }
    }
}

fn sampling(thread: &ThreadParams) -> Value {
    json!({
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
        "active_skill": thread.active_skill,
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
            if let Some(timing) = &pin.timing { timing.mark(crate::chat::request_timing::Stage::Claim); }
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
    pub(crate) fn record_explicit_compression_cap_intent(&mut self) {
        let stamp = &mut self.settings.get_mut().unwrap().compression_cap_intent;
        *stamp = stamp
            .checked_add(1)
            .expect("compression-cap intent exhausted");
    }

    pub(crate) fn compression_cap_intent(&self) -> u64 {
        self.settings.lock().unwrap().compression_cap_intent
    }

    pub(crate) fn compression_cap_fence(&self) -> Arc<std::sync::Mutex<CompressionCapFence>> {
        Arc::new(std::sync::Mutex::new(CompressionCapFence::capture(self)))
    }

    pub(crate) fn settings_revision(&self) -> SettingsRevision {
        let mut state = self.settings.lock().unwrap();
        state.observe(&self.thread);
        state.cas.current()
    }

    pub(crate) fn reset_settings_incarnation(&mut self) {
        let state = self.settings.get_mut().unwrap();
        state.cas = SettingsCas::new(SettingsIncarnation::fresh());
        state.observed = None;
    }

    pub(crate) fn has_queued_settings_pin(&self, request_id: &str) -> bool {
        self.settings
            .lock()
            .unwrap()
            .queued
            .contains_key(request_id)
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
        self.attach_settings_dispatch(Some(pin.settings));
    }

    /// The live thread with the running turn's pinned ordinary settings applied.
    pub(crate) fn effective_thread(&self) -> ThreadParams {
        let mut thread = self.thread.clone();
        if let Some(pinned) = self.settings.lock().unwrap().turn_settings.clone() {
            pinned.apply(&mut thread);
        }
        thread
    }

    pub(crate) fn turn_auto_enrichment_enabled(&self) -> Option<bool> {
        self.settings.lock().unwrap().turn_settings.as_ref().map_or(
            self.thread.auto_enrichment_enabled,
            |pinned| pinned.auto_enrichment_enabled,
        )
    }

    pub(crate) fn knowledge_enrichment_revision(&self) -> u64 {
        let settings = self.settings.lock().unwrap();
        settings.auto_enrichment_only_versions
            .filter(|&(_, end)| settings.turn_settings.is_some() && end == self.trajectory_version)
            .map_or(self.trajectory_version, |(start, _)| start)
    }

    /// A Send held before its first provider request (for example by a planner pause) keeps its pin.
    pub(crate) fn end_turn_settings(&mut self) {
        let state = self.settings.get_mut().unwrap();
        if !state.dispatched && state.awaiting_dispatch.as_ref().is_some_and(|pin| {
            pin.caps_error.is_none() || self.runtime.state != SessionState::Error
        }) {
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
            state.sends.finish(&pin.request_id, if state.dispatched { SendReceiptDisposition::Completed } else { SendReceiptDisposition::Rejected })
        });
        state.awaiting_message_id = None;
        state.dispatched = false;
        if changed { self.increment_version(); }
    }
}

/// Ordinary settings captured for a Send before preparation. Authority fields stay live.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PinnedOrdinary {
    model: String,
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
            model: thread.model.clone(),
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
    intent: u64,
    value: Option<usize>,
    pending: bool,
}

impl CompressionCapFence {
    pub(crate) fn capture(session: &ChatSession) -> Self {
        Self::from_thread(&session.thread, session.compression_cap_intent())
    }

    fn from_thread(thread: &ThreadParams, intent: u64) -> Self {
        Self {
            intent,
            value: thread.auto_compression_cap,
            pending: thread.auto_compression_cap_pending,
        }
    }
}

#[derive(Clone)]
pub(crate) struct SendPin {
    pub(in crate::chat) timing: Option<Arc<crate::chat::request_timing::RequestTiming>>,
    pub(in crate::chat) digest: Option<[u8; 32]>,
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
    pub(crate) fn refresh_before_preparation(
        &mut self,
        session: &ChatSession,
        caps: Result<(Arc<crate::caps::CodeAssistantCaps>, u64), crate::custom_error::ScratchError>,
    ) {
        self.ordinary = Arc::new(PinnedOrdinary::capture(&session.thread));
        self.settings.compression_cap = session.compression_cap_fence();
        let resolved = caps.and_then(|(caps, generation)| {
            let model = crate::caps::resolve_chat_model(caps.clone(), &session.thread.model)
                .map_err(|error| crate::custom_error::ScratchError::new(hyper::StatusCode::BAD_REQUEST, error))?;
            Ok((caps, generation, model.base.id.clone()))
        });
        match resolved {
            Ok((caps, generation, model_id)) => {
                self.settings.caps = Some(caps);
                self.settings.caps_generation = generation;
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
        if verify_settings {
            self.settings.check_settings(app, session)?;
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
    pub(crate) caps_generation: u64,
    pub(crate) model_id: String,
}

impl SettingsPin {
    pub(crate) fn verify(
        &self,
        app: &AppState,
        arc: &Arc<tokio::sync::Mutex<ChatSession>>,
        session: &ChatSession,
    ) -> Result<(), &'static str> {
        self.check(app, arc, session).map_err(SettingsCheckError::reason)
    }

    fn check(
        &self,
        app: &AppState,
        arc: &Arc<tokio::sync::Mutex<ChatSession>>,
        session: &ChatSession,
    ) -> Result<(), SettingsCheckError> {
        Self::verify_scope(app, arc, session)?;
        self.check_settings(app, session)
    }

    fn check_settings(&self, app: &AppState, session: &ChatSession) -> Result<(), SettingsCheckError> {
        if !admission_scope_open(session) {
            return Err("scope_changed".into());
        }
        self.caps_are_current(&app.gcx)?;
        let cap = CompressionCapFence::capture(session);
        Ok(Self::check_compression(&self.compression_cap.lock().unwrap(), &cap)?)
    }

    fn verify_scope(
        app: &AppState,
        arc: &Arc<tokio::sync::Mutex<ChatSession>>,
        session: &ChatSession,
    ) -> Result<(), SettingsCheckError> {
        let sessions = app.chat.sessions.try_read().map_err(|_| SettingsCheckError::Sessions)?;
        Ok(Self::check_scope(app, session, || Self::session_is_current(&sessions, arc, session))?)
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

    fn session_is_current(
        sessions: &HashMap<String, Arc<tokio::sync::Mutex<ChatSession>>>,
        arc: &Arc<tokio::sync::Mutex<ChatSession>>,
        session: &ChatSession,
    ) -> bool {
        sessions
            .get(&session.chat_id)
            .is_some_and(|current| Arc::ptr_eq(current, arc))
    }

    fn check_compression(
        pinned: &CompressionCapFence,
        current: &CompressionCapFence,
    ) -> Result<(), &'static str> {
        (pinned == current)
            .then_some(())
            .ok_or("auto_compression_cap_changed")
    }

    fn caps_are_current(&self, gcx: &crate::global_context::GlobalContext) -> Result<(), SettingsCheckError> {
        let caps = self.caps.as_ref().ok_or("model_unavailable")?;
        let cached = gcx.caps_state.try_read().map_err(|_| SettingsCheckError::Caps)?;
        let _generation = gcx
            .client_state_refresh
            .try_current_caps(self.caps_generation)
            .map_err(|_| SettingsCheckError::CapsGeneration)?
            .ok_or("model_configuration_changed")?;
        cached
            .caps
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, caps))
            .then_some(())
            .ok_or("model_configuration_changed".into())
    }

    pub(crate) fn reject(&self, session: &mut ChatSession, reason: &str, phase: &str) {
        let revision = session.settings_revision();
        session.emit(ChatEvent::Ack {
            client_request_id: self.request_id.clone(),
            accepted: false,
            result: Some(conflict_payload(reason, revision, phase)),
        });
        session.publish_send_event(SendEvent::SubmissionRejected {
            request_id: self.request_id.clone(),
            reason: reason.to_owned(),
            phase: phase.to_owned(),
            retryable: true,
        });
    }
}

pub(crate) const SETTINGS_BUSY: &str = "settings_busy";
const AUTHORITY_WAIT: Duration = Duration::from_millis(250);
enum SettingsCheckError {
    Refused(&'static str),
    Session,
    Sessions,
    Caps,
    CapsGeneration,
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

async fn wait_for_settings<T>(
    app: &AppState,
    session: &tokio::sync::Mutex<ChatSession>,
    mut cancelled: impl FnMut() -> bool,
    stop: impl std::future::Future<Output = ()>,
    mut check: impl FnMut() -> Result<T, SettingsCheckError>,
) -> Result<T, &'static str> {
    let expires = tokio::time::sleep(AUTHORITY_WAIT);
    tokio::pin!(stop, expires);
    loop {
        if cancelled() {
            return Err("send_interrupted");
        }
        if app.runtime.shutdown_flag.load(Ordering::Acquire) {
            return Err("engine_stopping");
        }
        let busy = match check() {
            Ok(value) => return Ok(value),
            Err(SettingsCheckError::Refused(reason)) => return Err(reason),
            Err(busy) => busy,
        };
        let available = async {
            match busy {
                SettingsCheckError::Session => drop(session.lock().await),
                SettingsCheckError::Sessions => drop(app.chat.sessions.read().await),
                SettingsCheckError::Caps => drop(app.gcx.caps_state.read().await),
                SettingsCheckError::CapsGeneration => app.gcx.client_state_refresh.wait_for_caps_generation_reader().await,
                SettingsCheckError::Refused(_) => unreachable!(),
            }
        };
        tokio::select! {
            biased;
            _ = &mut stop => return Err("send_interrupted"),
            _ = app.gcx.shutdown.cancelled() => return Err("engine_stopping"),
            _ = &mut expires => return Err(SETTINGS_BUSY),
            _ = available => {},
        }
    }
}

pub(crate) async fn verify_session_locked<'a>(
    app: &AppState,
    arc: &'a Arc<tokio::sync::Mutex<ChatSession>>,
    session: tokio::sync::MutexGuard<'a, ChatSession>,
    pin: &SendPin,
    verify_settings: bool,
) -> (tokio::sync::MutexGuard<'a, ChatSession>, Result<(), &'static str>) {
    match pin.verify(app, arc, &session, verify_settings) {
        Ok(()) => return (session, Ok(())),
        Err(SettingsCheckError::Refused(reason)) => return (session, Err(reason)),
        Err(_) => {}
    }
    let execution = session.execution_abort.clone();
    let cancellation = session.execution_cancellation.clone();
    let had_preparation = session.settings.lock().unwrap().preparing_pin(&pin.request_id)
        .is_some_and(|current| Arc::ptr_eq(&current.compression_cap, &pin.compression_cap));
    drop(session);
    let stop = async {
        tokio::select! {
            _ = cancellation.cancelled() => {},
            _ = pin.hook_cancellation.cancelled() => {},
        }
    };
    let result = wait_for_settings(app, arc, || pin.hook_cancellation.is_cancelled() || execution.load(Ordering::Acquire), stop, || {
        let session = arc.try_lock().map_err(|_| SettingsCheckError::Session)?;
        if !Arc::ptr_eq(&execution, &session.execution_abort) {
            return Err("send_interrupted".into());
        }
        if had_preparation && !session.settings.lock().unwrap().preparing_pin(&pin.request_id)
            .is_some_and(|current| Arc::ptr_eq(&current.compression_cap, &pin.compression_cap)) {
            return Err("scope_changed".into());
        }
        pin.verify(app, arc, &session, verify_settings)?;
        Ok(session)
    }).await;
    match result {
        Ok(session) => (session, Ok(())),
        Err(reason) => (arc.lock().await, Err(reason)),
    }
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
}

pub(crate) const SETTINGS_DISPATCH_REFUSED: &str =
    "Versioned prompt was not dispatched because its settings or session changed";
pub(crate) const MANAGED_CLOUD_CREDENTIALS_NOT_SUPPORTED: &str =
    "managed_cloud_credentials_not_supported";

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
        let result = wait_for_settings(&self.app, &self.session, || self.execution_abort.load(Ordering::Acquire), self.execution_cancellation.cancelled(), || {
            let mut session = self.session.try_lock().map_err(|_| SettingsCheckError::Session)?;
            if self.check_execution(&session).is_err() {
                return Err("send_interrupted".into());
            }
            if retry || !self.admitted.load(Ordering::Acquire) {
                match self.verify_pending_locked(&session) {
                    Ok(()) => {},
                    Err(SettingsCheckError::Refused(reason)) => {
                        self.pin.reject(&mut session, reason, "not_dispatched");
                        return Ok(Err(SETTINGS_DISPATCH_REFUSED.to_owned().into()));
                    }
                    Err(busy) => return Err(busy),
                }
            } else if admit {
                match SettingsPin::verify_scope(&self.app, &self.session, &session) {
                    Ok(()) => {},
                    Err(SettingsCheckError::Refused(_)) => return Ok(Err(SETTINGS_DISPATCH_REFUSED.to_owned().into())),
                    Err(busy) => return Err(busy),
                }
            }
            Ok(Ok(session))
        }).await;
        match result {
            Ok(result) => result,
            Err("send_interrupted") => Err(crate::chat::stream_core::ABORT_ERROR_MESSAGE.to_owned().into()),
            Err(reason) => {
                if retry || !self.admitted.load(Ordering::Acquire) {
                    if let Ok(mut session) = self.session.try_lock() {
                        self.pin.reject(&mut session, reason, "not_dispatched");
                    }
                }
                Err(SETTINGS_DISPATCH_REFUSED.to_owned().into())
            }
        }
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
            self.pin
                .reject(session, "model_override_changed", "not_dispatched");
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
    let admitted = scope.admitted.load(Ordering::Acquire);
    check(Some(&mut session))?;
    if admit && !admitted {
        if scope.main_request {
            scope.admitted.store(true, Ordering::Release);
            session.settings.get_mut().unwrap().dispatched = true;
        }
        if let Some(sender) = scope
            .count_start
            .as_ref()
            .and_then(|signal| signal.lock().unwrap().take())
        {
            let _ = sender.send(());
        }
    }
    Ok(())
}

pub(crate) async fn verify_provider_request() -> Result<(), LlmStreamError> {
    provider_boundary(false, false, |_| Ok(())).await
}

pub(crate) async fn verify_provider_retry() -> Result<(), LlmStreamError> {
    provider_boundary(false, true, |_| Ok(())).await
}

pub(crate) async fn admit_provider_request() -> Result<(), LlmStreamError> {
    admit_provider_request_checked(false, || Ok(())).await
}

pub(crate) async fn admit_provider_request_checked(
    retry: bool,
    check: impl FnOnce() -> Result<(), LlmStreamError>,
) -> Result<(), LlmStreamError> {
    admit_provider_request_with_session_check(retry, |_| check()).await
}

pub(crate) async fn admit_provider_request_with_session_check(
    retry: bool,
    check: impl FnOnce(Option<&mut ChatSession>) -> Result<(), LlmStreamError>,
) -> Result<(), LlmStreamError> {
    provider_boundary(true, retry, check).await
}

pub(crate) fn capture_provider_scope() -> Option<ProviderScope> {
    PROVIDER_SCOPE.try_with(Clone::clone).ok()
}

pub(crate) async fn scoped_cached_caps(
    gcx: &Arc<crate::global_context::GlobalContext>,
) -> Option<Result<Arc<crate::caps::CodeAssistantCaps>, crate::custom_error::ScratchError>> {
    let scope = capture_provider_scope()?;
    if !Arc::ptr_eq(gcx, &scope.app.gcx) {
        return None;
    }
    if let Some(error) = scope.pin.caps_error {
        return Some(Err(error));
    }
    Some(match verify_provider_request().await {
        Ok(()) if wait_for_settings(&scope.app, &scope.session, || scope.execution_abort.load(Ordering::Acquire), scope.execution_cancellation.cancelled(), || scope.pin.caps_are_current(gcx)).await.is_ok() => Ok(scope.pin.caps.expect("verified caps must be present")),
        Ok(()) => Err(crate::custom_error::ScratchError::new(
            hyper::StatusCode::CONFLICT,
            SETTINGS_DISPATCH_REFUSED.into(),
        )),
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
    session.abort_stream();
    session.set_runtime_state(SessionState::Idle, Some(SETTINGS_DISPATCH_REFUSED.into()));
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
    pub(crate) caps: Arc<crate::caps::CodeAssistantCaps>,
    pub(crate) caps_generation: u64,
    pub(crate) model_id: String,
    pub(crate) managed_cloud_refused: bool,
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
    pub(crate) fn caps_are_current(&self, gcx: &crate::global_context::GlobalContext) -> bool {
        self.model.as_ref().is_none_or(|model| {
            gcx.client_state_refresh.caps_generation() == model.caps_generation
                && gcx.caps_state.try_read().is_ok_and(|state| {
                    state
                        .caps
                        .as_ref()
                        .is_some_and(|caps| Arc::ptr_eq(caps, &model.caps))
                })
        })
    }

    /// The immutable settings pin of an admitted Send; capture it after the patch is applied.
    pub(crate) fn send_pin(
        &self,
        session: &ChatSession,
        revision: SettingsRevision,
        request_id: &str,
        digest: [u8; 32],
    ) -> SendPin {
        let model = self.model.as_ref();
        SendPin {
            timing: None,
            digest: Some(digest),
            settings: SettingsPin {
                revision,
                request_id: request_id.to_owned(),
                compression_cap: session.compression_cap_fence(),
                caps: model.map(|model| model.caps.clone()),
                caps_error: None,
                caps_generation: model.map_or(0, |model| model.caps_generation),
                model_id: model.map_or_else(String::new, |model| model.model_id.clone()),
            },
            ordinary: Arc::new(PinnedOrdinary::capture(&session.thread)),
            hook_cancellation: Default::default(),
        }
    }

    fn apply_thread(&self, thread: &mut ThreadParams, patch: &OrdinaryPatch) -> bool {
        let before = serde_json::to_value(&*thread).ok();
        let old_mode = thread.mode.clone();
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
    let (base, model, mode, include_project_info, task_meta, has_goal) = {
        let session = session_arc.lock().await;
        (
            session.settings_revision(),
            session.thread.model.clone(),
            session.thread.mode.clone(),
            session.thread.include_project_info,
            session.thread.task_meta.clone(),
            session.goal.is_some(),
        )
    };
    let proposed_model = patch
        .and_then(OrdinaryPatch::model)
        .unwrap_or(&model)
        .to_owned();
    let staged_model = if require_model || patch.and_then(OrdinaryPatch::model).is_some() {
        let caps_generation = app.gcx.client_state_refresh.caps_generation();
        let caps = crate::global_context::try_load_caps_quickly_if_not_present(app.gcx.clone(), 0)
            .await
            .map_err(|_| StageError::Conflict("model_unavailable"))?;
        let resolved = crate::caps::resolve_chat_model(caps.clone(), &proposed_model)
            .map_err(|_| StageError::Conflict("model_unavailable"))?;
        let managed_cloud_refused = resolved
            .base
            .extra_headers
            .get(refact_core::claude_backend::CLAUDE_TRANSPORT_HEADER)
            .is_some_and(|raw| {
                !serde_json::from_str::<ClaudeTransportConfig>(raw).is_ok_and(|config| {
                    serde_json::from_str::<Value>(raw).is_ok_and(|tag| tag.get("backend").is_some())
                        && guarded_claude_transport_allowed(&config)
                })
            });
        Some(StagedModel {
            caps,
            caps_generation,
            model_id: resolved.base.id.clone(),
            managed_cloud_refused,
        })
    } else {
        None
    };
    let mode = match patch.and_then(OrdinaryPatch::mode).filter(|to| *to != mode) {
        None => None,
        Some(to) => {
            let model = (!proposed_model.is_empty()).then_some(proposed_model.as_str());
            let to_config = crate::yaml_configs::customization_registry::get_mode_config(
                app.gcx.clone(),
                to,
                model,
            )
            .await
            .ok_or(StageError::Conflict("mode_unavailable"))?;
            let from_config = crate::yaml_configs::customization_registry::get_mode_config(
                app.gcx.clone(),
                &mode,
                model,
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
        pin: SendPin,
        digest: [u8; 32],
    ) -> Self {
        debug_assert!(matches!(
            request.command,
            crate::chat::types::ChatCommand::UserMessage { .. }
        ));
        debug_assert_eq!(request.client_request_id, pin.request_id);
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
    if patch.sets_compression_cap() {
        session.record_explicit_compression_cap_intent();
    }
    if !matches!(
        outcome.status,
        MutationStatus::Applied {
            changed: true
        }
    ) {
        return;
    }
    let model_changed = session.thread.model != before.old_model;
    let mode_changed = session.thread.mode != before.old_mode;
    if model_changed {
        crate::chat::trajectory_ops::sanitize_messages_for_model_switch(&mut session.messages);
    }
    if model_changed || mode_changed {
        session.release_turn_only_state();
    }
    let mut params = patch.as_json();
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
    let auto_enrichment_only = params.as_object().is_some_and(|fields| {
        fields.len() == 1 && fields.contains_key("auto_enrichment_enabled")
    });
    let previous_version = session.trajectory_version;
    publish_locked(session, params, true);
    if auto_enrichment_only {
        let end = session.trajectory_version;
        let settings = session.settings.get_mut().unwrap();
        let start = settings.auto_enrichment_only_versions
            .filter(|&(_, previous_end)| previous_end == previous_version)
            .map_or(previous_version, |(start, _)| start);
        settings.auto_enrichment_only_versions = Some((start, end));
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

pub(super) fn apply_versioned_locked(
    session: &mut ChatSession,
    mutation: &SettingsMutation,
    staged: &StagedSettings,
) -> Result<MutationOutcome, SettingsConflict> {
    session.settings_revision();
    let before = begin_effects(session);
    let outcome = {
        let state = session.settings.get_mut().unwrap();
        let outcome =
            state
                .cas
                .apply_standalone_with(&mut session.thread, mutation, |thread, patch| {
                    staged.apply_thread(thread, patch)
                })?;
        state.observe_cas_application(&session.thread);
        outcome
    };
    finish_effects(session, before, mutation.patch(), staged, &outcome);
    session.publish_send_event(settings_event(&outcome));
    Ok(outcome)
}

pub(super) fn admit_send_locked(
    session: &mut ChatSession,
    settings: SendSettings<'_>,
    staged: &StagedSettings,
) -> Result<SendAdmission, SettingsConflict> {
    session.settings_revision();
    let before = begin_effects(session);
    let result = {
        let state = session.settings.get_mut().unwrap();
        let result =
            state
                .cas
                .admit_send_with(&mut session.thread, settings, |thread, patch| {
                    staged.apply_thread(thread, patch)
                })?;
        state.observe_cas_application(&session.thread);
        result
    };
    if let (Some(outcome), SendSettings::Pending(mutation)) = (result.mutation.as_ref(), settings) {
        finish_effects(session, before, mutation.patch(), staged, outcome);
        session.publish_send_event(settings_event(outcome));
    }
    Ok(result)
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
#[cfg(test)]
pub(crate) async fn install_test_send_caps(app: &AppState) -> String {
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
#[cfg(test)]
pub(crate) fn queued_user_message(
    request_id: &str,
    fields: Value,
) -> crate::chat::types::CommandRequest {
    let list = |name: &str| -> Vec<Value> {
        fields
            .get(name)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    crate::chat::types::CommandRequest {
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
#[cfg(test)]
pub(crate) fn test_command_request(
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
    caps_generation: u64,
    request: crate::chat::types::CommandRequest,
) {
    let model_id = crate::caps::resolve_chat_model(caps.clone(), &session.thread.model)
        .map(|model| model.base.id.clone())
        .unwrap_or_default();
    let pin = SendPin {
        timing: None,
        digest: None,
        settings: SettingsPin {
            revision: session.settings_revision(),
            request_id: request.client_request_id.clone(),
            compression_cap: session.compression_cap_fence(),
            caps: Some(caps),
            caps_error: None,
            caps_generation,
            model_id,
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
    admit_test_send(session, Arc::new(Default::default()), u64::MAX, request);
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
    let generation = app.gcx.client_state_refresh.caps_generation();
    admit_test_send(&mut *session_arc.lock().await, caps, generation, request);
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
        caps_generation: app.gcx.client_state_refresh.caps_generation(),
        model_id: session.thread.model.clone(),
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
#[tokio::test(start_paused = true)]
async fn settings_generation_wait_only_wakes_when_the_writer_releases() {
    struct Wakes(std::sync::atomic::AtomicUsize);
    impl futures::task::ArcWake for Wakes {
        fn wake_by_ref(wakes: &Arc<Self>) {
            wakes.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
    let session = tokio::sync::Mutex::new(ChatSession::new("settings-wake".into()));
    let refresh = &app.gcx.client_state_refresh;
    let generation = refresh.caps_generation();
    let writer = refresh.test_caps_generation_writer();
    let mut wait = Box::pin(wait_for_settings(&app, &session, || false, std::future::pending(), || {
        refresh.try_current_caps(generation)
            .map_err(|_| SettingsCheckError::CapsGeneration)?
            .map(drop)
            .ok_or("model_configuration_changed".into())
    }));
    let wakes = Arc::new(Wakes(Default::default()));
    let waker = futures::task::waker_ref(&wakes);
    assert!(std::future::Future::poll(wait.as_mut(), &mut std::task::Context::from_waker(&waker)).is_pending());
    tokio::time::advance(Duration::from_millis(100)).await;
    assert_eq!(wakes.0.load(Ordering::Relaxed), 0);
    let released_at = tokio::time::Instant::now();
    drop(writer);
    assert_eq!(wakes.0.load(Ordering::Relaxed), 1);
    assert_eq!(wait.await, Ok(()));
    assert_eq!(tokio::time::Instant::now(), released_at);
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn prepared_settings_wait_for_caps_writers_and_refuse_a_changed_generation() {
    use tokio::sync::Mutex;
    let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
    install_test_send_caps(&app).await;
    let refresh = &app.gcx.client_state_refresh;
    let generation = refresh.caps_generation();
    let first = refresh.try_current_caps(generation).ok().flatten().unwrap();
    assert!(refresh.try_current_caps(generation).ok().flatten().is_some());
    drop(first);
    for changed in [false, true] {
        let id = uuid::Uuid::new_v4().to_string();
        let arc = Arc::new(Mutex::new(ChatSession::new(id.clone())));
        app.chat.sessions.write().await.insert(id, arc.clone());
        enqueue_live_test_send(&app, &arc, queued_user_message("send", json!({"content":"pending"}))).await;
        let mut live = arc.lock().await;
        live.settings.get_mut().unwrap().claim_queued("send");
        let pin = live.settings.get_mut().unwrap().take_preparing("send").unwrap();
        let cached = app.gcx.caps_state.write().await;
        let mut writer = refresh.test_caps_generation_writer();
        let mut verify = Box::pin(verify_session_locked(&app, &arc, live, &pin, true));
        assert!(futures::poll!(verify.as_mut()).is_pending());
        assert!(arc.try_lock().is_ok(), "the retry must not keep the session locked");
        if changed {
            *writer += 1;
        }
        drop(writer);
        drop(cached);
        let (mut live, result) = verify.await;
        if changed {
            assert_eq!(result, Err("model_configuration_changed"));
            continue;
        }
        result.unwrap();
        live.append_admitted_input(crate::call_validation::ChatMessage::new("user".into(), "pending".into()));
        let execution_abort = live.execution_abort.clone();
        let execution_cancellation = live.execution_cancellation.clone();
        let settings = pin.settings.clone();
        live.attach_send_dispatch(pin);
        drop(live);
        let (count_start, mut dispatched) = tokio::sync::oneshot::channel();
        let scope = ProviderScope {
            app: app.clone(), session: arc.clone(), pin: settings, execution_abort, execution_cancellation,
            main_request: true, admitted: Default::default(), count_start: Some(Arc::new(std::sync::Mutex::new(Some(count_start)))),
        };
        with_provider_scope(Some(scope.clone()), async {
            admit_provider_request().await.unwrap();
            assert_eq!(dispatched.try_recv(), Ok(()));
            assert!(scope.count_start.unwrap().lock().unwrap().is_none());
        }).await;
    }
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
