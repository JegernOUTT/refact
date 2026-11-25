use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use headless_chrome::browser::transport::CommandDeadlineGuard;
use headless_chrome::protocol::cdp::types::Event;
use headless_chrome::protocol::cdp::{Fetch, Network};
use headless_chrome::Tab;

use super::events::{now_ms, AuthChallenge, AuthResolvedBy, ShellEvent};
use super::journal::HumanActivityKind;
use super::{PromptError, TabInstall};
use crate::dialogs::ShellFacts;
use crate::RuntimeOwnership;

pub const PROMPT_TIMEOUT: Duration = Duration::from_secs(300);
const RETRY_WINDOW: Duration = Duration::from_secs(60);
const WATCH_TICK: Duration = Duration::from_millis(500);
const ANSWER_BUDGET: Duration = Duration::from_secs(5);
const REALM_CAP: usize = 256;
const CREDENTIAL_MEMORY: usize = 256;
const NETWORK_ID_MEMORY: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthRoute {
    AgentCredentials,
    Cancel,
    Prompt,
}

pub fn auth_route(
    agent_credentials: bool,
    main_document: bool,
    agent_active: bool,
    viewer_attached: bool,
) -> AuthRoute {
    if agent_credentials {
        AuthRoute::AgentCredentials
    } else if main_document && viewer_attached && !agent_active {
        AuthRoute::Prompt
    } else {
        AuthRoute::Cancel
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Incoming {
    pub request_id: String,
    pub frame_id: String,
    pub document: bool,
    pub origin: String,
    pub realm: String,
    pub scheme: String,
    pub is_proxy: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Reply {
    Configured,
    Cancel,
    Hold,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AuthError {
    Gone,
    Failed(String),
}

pub enum AuthAnswer {
    Provide { username: String, password: String },
    Cancel,
}

pub(crate) trait AuthPort: Send + Sync {
    fn current(&self) -> bool;
    fn facts(&self, tab_id: &str) -> ShellFacts;
    fn publish(&self, event: ShellEvent);
    fn reply(&self, request_id: &str, answer: AuthAnswer) -> Result<(), AuthError>;
}

struct Pending {
    challenge: AuthChallenge,
    request_id: String,
    network_id: Option<String>,
    opened: Instant,
    answer: Option<AuthResolvedBy>,
}

struct Provided {
    key: (String, String, String, bool),
    at: Instant,
}

struct TabAuth {
    port: Arc<dyn AuthPort>,
    tab: Weak<Tab>,
    main_frame: String,
    pending: Option<Pending>,
    provided: Option<Provided>,
    credentialed: VecDeque<String>,
    network_ids: VecDeque<(String, String)>,
}

impl TabAuth {
    fn resolve(&mut self, tab_id: &str, by: AuthResolvedBy) -> Option<Pending> {
        let pending = self.pending.take()?;
        self.port.publish(ShellEvent::AuthResolved {
            tab_id: tab_id.to_owned(),
            auth_id: pending.challenge.auth_id.clone(),
            by,
        });
        Some(pending)
    }
}

#[derive(Default)]
struct AuthState {
    tabs: HashMap<String, TabAuth>,
    watching: bool,
    watchdog: Option<JoinHandle<()>>,
    timeout: Option<Duration>,
}

impl AuthState {
    fn live(&mut self, tab_id: &str) -> Option<&mut TabAuth> {
        self.tabs.get_mut(tab_id).filter(|tab| tab.port.current())
    }

    fn expired(&mut self, now: Instant, timeout: Duration) -> Vec<(String, String, String)> {
        self.tabs.retain(|_, tab| tab.port.current());
        let mut expired = Vec::new();
        for (tab_id, tab) in &mut self.tabs {
            if let Some(pending) = tab
                .pending
                .as_mut()
                .filter(|pending| pending.answer.is_none())
                .filter(|pending| now.saturating_duration_since(pending.opened) >= timeout)
            {
                pending.answer = Some(AuthResolvedBy::Timeout);
                expired.push((
                    tab_id.clone(),
                    pending.challenge.auth_id.clone(),
                    pending.request_id.clone(),
                ));
            }
        }
        expired
    }
}

#[derive(Default)]
pub(crate) struct RuntimeAuth {
    state: Arc<Mutex<AuthState>>,
}

impl RuntimeAuth {
    fn lock(&self) -> MutexGuard<'_, AuthState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn attach(&self, tab_id: &str, tab: Weak<Tab>, port: Arc<dyn AuthPort>) -> bool {
        let mut state = self.lock();
        state.tabs.retain(|_, tab| tab.port.current());
        if state
            .tabs
            .get(tab_id)
            .is_some_and(|known| known.tab.ptr_eq(&tab))
        {
            return false;
        }
        state.tabs.insert(
            tab_id.to_owned(),
            TabAuth {
                port,
                tab,
                main_frame: tab_id.to_owned(),
                pending: None,
                provided: None,
                credentialed: VecDeque::new(),
                network_ids: VecDeque::new(),
            },
        );
        true
    }

    pub(crate) fn has_tab(&self, tab_id: &str) -> bool {
        self.lock().live(tab_id).is_some()
    }

    pub(crate) fn pending(&self, tab_id: &str) -> Option<AuthChallenge> {
        let mut state = self.lock();
        let pending = state.live(tab_id)?.pending.as_ref()?;
        pending.answer.is_none().then(|| pending.challenge.clone())
    }

    fn challenge(&self, tab_id: &str, incoming: Incoming, agent_credentials: bool) -> Reply {
        let mut state = self.lock();
        let Some(tab) = state.live(tab_id) else {
            return Reply::Cancel;
        };
        if agent_credentials && !tab.credentialed.contains(&incoming.request_id) {
            if tab.credentialed.len() == CREDENTIAL_MEMORY {
                tab.credentialed.pop_front();
            }
            tab.credentialed.push_back(incoming.request_id);
            return Reply::Configured;
        }
        let facts = tab.port.facts(tab_id);
        let main_document = incoming.document && incoming.frame_id == tab.main_frame;
        if auth_route(
            false,
            main_document,
            facts.agent_active,
            facts.viewer_attached,
        ) != AuthRoute::Prompt
        {
            return Reply::Cancel;
        }
        let superseded = tab.pending.take().and_then(|previous| {
            tab.port.publish(ShellEvent::AuthResolved {
                tab_id: tab_id.to_owned(),
                auth_id: previous.challenge.auth_id,
                by: previous.answer.unwrap_or(AuthResolvedBy::Navigation),
            });
            previous.answer.is_none().then_some(previous.request_id)
        });
        let key = (
            incoming.origin.clone(),
            incoming.realm.clone(),
            incoming.scheme.clone(),
            incoming.is_proxy,
        );
        let now = Instant::now();
        let retry = tab.provided.take().is_some_and(|provided| {
            provided.key == key && now.saturating_duration_since(provided.at) <= RETRY_WINDOW
        });
        let challenge = AuthChallenge {
            auth_id: uuid::Uuid::new_v4().simple().to_string(),
            insecure: !incoming.origin.starts_with("https:"),
            origin: incoming.origin,
            realm: incoming.realm.chars().take(REALM_CAP).collect(),
            scheme: incoming.scheme,
            is_proxy: incoming.is_proxy,
            retry,
            opened_ms: now_ms(),
        };
        tab.port.publish(ShellEvent::AuthRequired {
            tab_id: tab_id.to_owned(),
            auth: challenge.clone(),
        });
        let network_id = tab
            .network_ids
            .iter()
            .find(|(request, _)| *request == incoming.request_id)
            .map(|(_, network)| network.clone());
        tab.pending = Some(Pending {
            challenge,
            request_id: incoming.request_id,
            network_id,
            opened: now,
            answer: None,
        });
        let port = tab.port.clone();
        self.ensure_watchdog(&mut state);
        drop(state);
        if let Some(superseded) = superseded {
            let _ = port.reply(&superseded, AuthAnswer::Cancel);
        }
        Reply::Hold
    }

    pub(crate) fn respond(
        &self,
        tab_id: &str,
        auth_id: &str,
        answer: AuthAnswer,
    ) -> Result<(), PromptError> {
        let by = match answer {
            AuthAnswer::Provide {
                ..
            } => AuthResolvedBy::User,
            AuthAnswer::Cancel => AuthResolvedBy::Cancel,
        };
        let (port, request_id) = {
            let mut state = self.lock();
            let tab = state.live(tab_id).ok_or(PromptError::Stale)?;
            let pending = tab
                .pending
                .as_mut()
                .filter(|pending| pending.challenge.auth_id == auth_id && pending.answer.is_none())
                .ok_or(PromptError::Stale)?;
            pending.answer = Some(by);
            let challenge = &pending.challenge;
            let key = (
                challenge.origin.clone(),
                challenge.realm.clone(),
                challenge.scheme.clone(),
                challenge.is_proxy,
            );
            let request_id = pending.request_id.clone();
            tab.provided = (by == AuthResolvedBy::User).then(|| Provided {
                key,
                at: Instant::now(),
            });
            (tab.port.clone(), request_id)
        };
        let result = port.reply(&request_id, answer);
        let mut state = self.lock();
        let ours = state.tabs.get_mut(tab_id).filter(|tab| {
            tab.pending
                .as_ref()
                .is_some_and(|pending| pending.challenge.auth_id == auth_id)
        });
        match result {
            Ok(()) => {
                if let Some(tab) = ours {
                    tab.resolve(tab_id, by);
                }
                Ok(())
            }
            Err(AuthError::Gone) => {
                if let Some(tab) = ours {
                    tab.resolve(tab_id, AuthResolvedBy::Navigation);
                }
                Err(PromptError::Stale)
            }
            Err(AuthError::Failed(error)) => {
                if let Some(tab) = ours {
                    tab.provided = None;
                    if let Some(pending) = tab.pending.as_mut() {
                        pending.answer = None;
                    }
                }
                Err(PromptError::Failed(format!(
                    "Could not answer the sign-in request: {error}"
                )))
            }
        }
    }

    fn committed(&self, tab_id: &str, frame_id: &str) {
        let mut state = self.lock();
        if let Some(tab) = state.live(tab_id) {
            tab.main_frame = frame_id.to_owned();
            tab.provided = None;
            if tab
                .pending
                .as_ref()
                .is_some_and(|pending| pending.answer.is_none())
            {
                tab.resolve(tab_id, AuthResolvedBy::Navigation);
            }
        }
    }

    fn request_paused(&self, tab_id: &str, request_id: &str, network_id: Option<&str>) {
        let mut state = self.lock();
        let (Some(network_id), Some(tab)) = (network_id, state.live(tab_id)) else {
            return;
        };
        if tab.network_ids.len() == NETWORK_ID_MEMORY {
            tab.network_ids.pop_front();
        }
        tab.network_ids
            .push_back((request_id.to_owned(), network_id.to_owned()));
    }

    fn stopped(&self, tab_id: &str, frame_id: &str) {
        let mut state = self.lock();
        let Some(tab) = state.live(tab_id).filter(|tab| tab.main_frame == frame_id) else {
            return;
        };
        if !tab
            .pending
            .as_ref()
            .is_some_and(|pending| pending.answer.is_none())
        {
            return;
        }
        let port = tab.port.clone();
        let stopped = tab.resolve(tab_id, AuthResolvedBy::Navigation);
        drop(state);
        if let Some(stopped) = stopped {
            let _ = port.reply(&stopped.request_id, AuthAnswer::Cancel);
        }
    }

    fn request_failed(&self, tab_id: &str, network_id: &str) {
        let mut state = self.lock();
        if let Some(tab) = state.live(tab_id).filter(|tab| {
            tab.pending.as_ref().is_some_and(|pending| {
                pending.answer.is_none() && pending.network_id.as_deref() == Some(network_id)
            })
        }) {
            tab.resolve(tab_id, AuthResolvedBy::Navigation);
        }
    }

    fn time_out(&self, expired: Vec<(String, String, String)>) {
        for (tab_id, auth_id, request_id) in expired {
            let port = self.lock().live(&tab_id).map(|tab| tab.port.clone());
            if let Some(port) = port {
                let _ = port.reply(&request_id, AuthAnswer::Cancel);
            }
            let mut state = self.lock();
            if let Some(tab) = state.tabs.get_mut(&tab_id).filter(|tab| {
                tab.pending
                    .as_ref()
                    .is_some_and(|pending| pending.challenge.auth_id == auth_id)
            }) {
                tab.resolve(&tab_id, AuthResolvedBy::Timeout);
            }
        }
    }

    fn ensure_watchdog(&self, state: &mut AuthState) {
        if state.watching {
            return;
        }
        if let Some(previous) = state.watchdog.take() {
            let _ = previous.join();
        }
        let auth = Arc::downgrade(&self.state);
        match std::thread::Builder::new()
            .name("browser-auth-watch".into())
            .spawn(move || watch(auth))
        {
            Ok(handle) => {
                state.watching = true;
                state.watchdog = Some(handle);
            }
            Err(error) => tracing::warn!("Could not watch browser sign-in prompts: {error}"),
        }
    }
}

fn watch(state: Weak<Mutex<AuthState>>) {
    loop {
        std::thread::sleep(WATCH_TICK);
        let Some(state) = state.upgrade() else {
            return;
        };
        let auth = RuntimeAuth {
            state,
        };
        let expired = {
            let mut state = auth.lock();
            let timeout = state.timeout.unwrap_or(PROMPT_TIMEOUT);
            let expired = state.expired(Instant::now(), timeout);
            if expired.is_empty() && state.tabs.values().all(|tab| tab.pending.is_none()) {
                state.watching = false;
                return;
            }
            expired
        };
        auth.time_out(expired);
    }
}

struct TabAuthPort {
    ownership: Weak<RuntimeOwnership>,
    epoch: u64,
    tab: Weak<Tab>,
}

impl AuthPort for TabAuthPort {
    fn current(&self) -> bool {
        self.tab.strong_count() > 0
            && self
                .ownership
                .upgrade()
                .is_some_and(|ownership| ownership.is_connection_epoch(self.epoch))
    }

    fn facts(&self, tab_id: &str) -> ShellFacts {
        self.ownership
            .upgrade()
            .map_or_else(ShellFacts::default, |ownership| ShellFacts {
                agent_active: ownership.shell_journal().agent_active(tab_id),
                viewer_attached: super::dialogs::viewer_watches(
                    ownership.viewer_attached(tab_id),
                    ownership.shell_events().map(|events| &**events),
                    tab_id,
                ),
            })
    }

    fn publish(&self, event: ShellEvent) {
        if let Some(events) = self
            .ownership
            .upgrade()
            .and_then(|ownership| ownership.shell_events().cloned())
        {
            events.publish_in_epoch(self.epoch, event);
        }
    }

    fn reply(&self, request_id: &str, answer: AuthAnswer) -> Result<(), AuthError> {
        let tab = self.tab.upgrade().ok_or(AuthError::Gone)?;
        let _deadline = CommandDeadlineGuard::local(Instant::now() + ANSWER_BUDGET);
        tab.call_method(Fetch::ContinueWithAuth {
            request_id: request_id.to_owned(),
            auth_challenge_response: challenge_response(answer),
        })
        .map(|_| ())
        .map_err(|error| {
            let error = error.to_string();
            if error
                .to_ascii_lowercase()
                .contains("invalid interceptionid")
            {
                AuthError::Gone
            } else {
                AuthError::Failed(error)
            }
        })
    }
}

fn challenge_response(answer: AuthAnswer) -> Fetch::AuthChallengeResponse {
    match answer {
        AuthAnswer::Provide {
            username,
            password,
        } => Fetch::AuthChallengeResponse {
            response: Fetch::AuthChallengeResponseResponse::ProvideCredentials,
            username: Some(username),
            password: Some(password),
        },
        AuthAnswer::Cancel => cancel(),
    }
}

fn cancel() -> Fetch::AuthChallengeResponse {
    Fetch::AuthChallengeResponse {
        response: Fetch::AuthChallengeResponseResponse::CancelAuth,
        username: None,
        password: None,
    }
}

fn incoming(event: &Fetch::events::AuthRequiredEvent) -> Incoming {
    let params = &event.params;
    Incoming {
        request_id: params.request_id.clone(),
        frame_id: params.frame_id.clone(),
        document: params.resource_Type == Network::ResourceType::Document,
        origin: params.auth_challenge.origin.clone(),
        realm: params.auth_challenge.realm.clone(),
        scheme: params.auth_challenge.scheme.clone(),
        is_proxy: params.auth_challenge.source == Some(Fetch::AuthChallengeSource::Proxy),
    }
}

pub fn install(context: &TabInstall<'_>) -> Result<(), String> {
    let tab_id = context.tab.get_target_id().to_string();
    let port = Arc::new(TabAuthPort {
        ownership: Arc::downgrade(context.ownership),
        epoch: context.epoch,
        tab: Arc::downgrade(context.tab),
    });
    if !context
        .ownership
        .shell_auth
        .attach(&tab_id, Arc::downgrade(context.tab), port)
    {
        return Ok(());
    }
    let ownership = Arc::downgrade(context.ownership);
    let hook_tab = tab_id.clone();
    context.tab.set_auth_required_hook(Some(Arc::new(
        move |event: &Fetch::events::AuthRequiredEvent,
              configured: &Fetch::AuthChallengeResponse|
              -> Option<Fetch::AuthChallengeResponse> {
            let agent_credentials =
                configured.response == Fetch::AuthChallengeResponseResponse::ProvideCredentials;
            let reply = match ownership.upgrade() {
                Some(ownership) => {
                    ownership
                        .shell_auth
                        .challenge(&hook_tab, incoming(event), agent_credentials)
                }
                None => Reply::Cancel,
            };
            match reply {
                Reply::Configured => Some(configured.clone()),
                Reply::Cancel => Some(cancel()),
                Reply::Hold => None,
            }
        },
    )));
    let ownership = Arc::downgrade(context.ownership);
    context
        .tab
        .add_event_listener(Arc::new(move |event: &Event| {
            let Some(ownership) = ownership.upgrade() else {
                return;
            };
            let auth = &ownership.shell_auth;
            match event {
                Event::PageFrameNavigated(event) if event.params.frame.parent_id.is_none() => {
                    auth.committed(&tab_id, &event.params.frame.id)
                }
                Event::FetchRequestPaused(event) => auth.request_paused(
                    &tab_id,
                    &event.params.request_id,
                    event.params.network_id.as_deref(),
                ),
                Event::PageFrameStoppedLoading(event) => {
                    auth.stopped(&tab_id, &event.params.frame_id)
                }
                Event::NetworkLoadingFailed(event) => {
                    auth.request_failed(&tab_id, &event.params.request_id)
                }
                _ => {}
            }
        }))
        .map_err(|error| format!("Failed to add browser sign-in listener: {error}"))?;
    Ok(())
}

pub fn wants_document_pattern(ownership: &crate::RuntimeOwnership, tab_id: &str) -> bool {
    ownership.shell_auth.has_tab(tab_id)
}

pub fn pending(ownership: &RuntimeOwnership, tab_id: &str) -> Option<AuthChallenge> {
    ownership.shell_auth.pending(tab_id)
}

pub fn has_tab(ownership: &RuntimeOwnership, tab_id: &str) -> bool {
    ownership.shell_auth.has_tab(tab_id)
}

pub fn respond(
    ownership: &RuntimeOwnership,
    tab_id: &str,
    auth_id: &str,
    answer: AuthAnswer,
) -> Result<(), PromptError> {
    ownership.shell_auth.respond(tab_id, auth_id, answer)?;
    ownership
        .shell_journal()
        .record_human(tab_id, HumanActivityKind::Auth);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::super::dialogs::live;
    use super::*;

    type DuringReply = Box<dyn FnOnce() + Send>;

    #[derive(Default)]
    struct FakePort {
        stale: AtomicBool,
        agent: AtomicBool,
        hidden: AtomicBool,
        events: Mutex<Vec<ShellEvent>>,
        replies: Mutex<Vec<(String, Fetch::AuthChallengeResponse)>>,
        fail: Mutex<Option<AuthError>>,
        during_reply: Mutex<Option<DuringReply>>,
    }

    impl FakePort {
        fn events(&self) -> Vec<ShellEvent> {
            self.events.lock().unwrap().clone()
        }
        fn replies(&self) -> Vec<(String, Fetch::AuthChallengeResponseResponse)> {
            self.replies
                .lock()
                .unwrap()
                .iter()
                .map(|(id, reply)| (id.clone(), reply.response.clone()))
                .collect()
        }
    }

    impl AuthPort for FakePort {
        fn current(&self) -> bool {
            !self.stale.load(Ordering::SeqCst)
        }
        fn facts(&self, _tab_id: &str) -> ShellFacts {
            ShellFacts {
                agent_active: self.agent.load(Ordering::SeqCst),
                viewer_attached: !self.hidden.load(Ordering::SeqCst),
            }
        }
        fn publish(&self, event: ShellEvent) {
            self.events.lock().unwrap().push(event);
        }
        fn reply(&self, request_id: &str, answer: AuthAnswer) -> Result<(), AuthError> {
            self.replies
                .lock()
                .unwrap()
                .push((request_id.to_owned(), challenge_response(answer)));
            let during_reply = self.during_reply.lock().unwrap().take();
            if let Some(during_reply) = during_reply {
                during_reply();
            }
            self.fail.lock().unwrap().take().map_or(Ok(()), Err)
        }
    }

    fn attached() -> (RuntimeAuth, Arc<FakePort>) {
        let auth = RuntimeAuth::default();
        let port = Arc::new(FakePort::default());
        assert!(auth.attach("tab", Weak::new(), port.clone()));
        (auth, port)
    }

    fn incoming(request_id: &str, frame_id: &str, document: bool, realm: &str) -> Incoming {
        Incoming {
            request_id: request_id.into(),
            frame_id: frame_id.into(),
            document,
            origin: "http://127.0.0.1:8123".into(),
            realm: realm.into(),
            scheme: "basic".into(),
            is_proxy: false,
        }
    }

    fn top(request_id: &str) -> Incoming {
        incoming(request_id, "tab", true, "Pixel realm")
    }

    fn held(auth: &RuntimeAuth) -> AuthChallenge {
        auth.pending("tab").expect("a sign-in prompt is held")
    }

    fn resolved(challenge: &AuthChallenge, by: AuthResolvedBy) -> ShellEvent {
        ShellEvent::AuthResolved {
            tab_id: "tab".into(),
            auth_id: challenge.auth_id.clone(),
            by,
        }
    }

    fn provide(auth: &RuntimeAuth, challenge: &AuthChallenge) -> Result<(), PromptError> {
        auth.respond(
            "tab",
            &challenge.auth_id,
            AuthAnswer::Provide {
                username: "pixel-user".into(),
                password: "s3cret-pass".into(),
            },
        )
    }

    use Fetch::AuthChallengeResponseResponse::{CancelAuth, ProvideCredentials};

    #[test]
    fn auth_route_prompts_only_for_a_watched_top_level_document_without_agent_credentials() {
        for (main_document, agent_active, viewer) in [
            (true, false, true),
            (true, true, true),
            (true, false, false),
            (false, false, true),
        ] {
            assert_eq!(
                auth_route(true, main_document, agent_active, viewer),
                AuthRoute::AgentCredentials
            );
        }
        assert_eq!(auth_route(false, true, false, true), AuthRoute::Prompt);
        assert_eq!(auth_route(false, true, true, true), AuthRoute::Cancel);
        assert_eq!(auth_route(false, true, false, false), AuthRoute::Cancel);
        assert_eq!(auth_route(false, false, false, true), AuthRoute::Cancel);
    }

    #[test]
    fn a_watched_top_level_challenge_is_held_until_the_user_signs_in() {
        let (auth, port) = attached();
        assert_eq!(auth.challenge("tab", top("request-1"), false), Reply::Hold);
        assert!(
            port.replies().is_empty(),
            "a held challenge gets no reply yet"
        );
        let challenge = held(&auth);
        assert_eq!(
            (
                challenge.origin.as_str(),
                challenge.realm.as_str(),
                challenge.scheme.as_str(),
                challenge.is_proxy,
                challenge.retry,
                challenge.insecure
            ),
            (
                "http://127.0.0.1:8123",
                "Pixel realm",
                "basic",
                false,
                false,
                true
            )
        );
        assert_eq!(
            port.events(),
            vec![ShellEvent::AuthRequired {
                tab_id: "tab".into(),
                auth: challenge.clone()
            }]
        );
        for (tab, id) in [
            ("tab", "not-the-prompt"),
            ("other-tab", challenge.auth_id.as_str()),
        ] {
            assert!(matches!(
                auth.respond(tab, id, AuthAnswer::Cancel),
                Err(PromptError::Stale)
            ));
        }
        assert!(port.replies().is_empty(), "stale ids never reach Chrome");
        assert_eq!(held(&auth), challenge);

        provide(&auth, &challenge).unwrap();
        let replies = port.replies.lock().unwrap().clone();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].0, "request-1");
        assert_eq!(replies[0].1.response, ProvideCredentials);
        assert_eq!(replies[0].1.username.as_deref(), Some("pixel-user"));
        assert_eq!(replies[0].1.password.as_deref(), Some("s3cret-pass"));
        assert!(auth.pending("tab").is_none());
        assert!(matches!(
            provide(&auth, &challenge),
            Err(PromptError::Stale)
        ));
        assert_eq!(port.replies().len(), 1, "one answer per challenge");
        assert_eq!(
            port.events().last(),
            Some(&resolved(&challenge, AuthResolvedBy::User))
        );
        let wire = serde_json::to_string(&port.events()).unwrap();
        assert!(
            !wire.contains("s3cret-pass") && !wire.contains("pixel-user"),
            "{wire}"
        );
    }

    #[test]
    fn a_repeated_challenge_after_provided_credentials_is_a_retry() {
        let (auth, port) = attached();
        auth.challenge("tab", top("request-1"), false);
        provide(&auth, &held(&auth)).unwrap();
        assert_eq!(auth.challenge("tab", top("request-1"), false), Reply::Hold);
        let retry = held(&auth);
        assert!(retry.retry);
        auth.respond("tab", &retry.auth_id, AuthAnswer::Cancel)
            .unwrap();
        auth.challenge("tab", top("request-2"), false);
        assert!(!held(&auth).retry, "a cancel is not a provided answer");
        provide(&auth, &held(&auth)).unwrap();
        auth.challenge(
            "tab",
            incoming("request-3", "tab", true, "Other realm"),
            false,
        );
        assert!(!held(&auth).retry, "another realm is a new sign-in");
        provide(&auth, &held(&auth)).unwrap();
        auth.committed("tab", "tab");
        auth.challenge(
            "tab",
            incoming("request-4", "tab", true, "Other realm"),
            false,
        );
        assert!(!held(&auth).retry, "a committed page ends the attempt");
        assert_eq!(
            port.replies()
                .into_iter()
                .map(|(_, reply)| reply)
                .collect::<Vec<_>>(),
            vec![
                ProvideCredentials,
                CancelAuth,
                ProvideCredentials,
                ProvideCredentials
            ]
        );
    }

    #[test]
    fn every_other_challenge_is_cancelled_explicitly_without_a_prompt() {
        let (auth, port) = attached();
        assert_eq!(
            auth.challenge("tab", incoming("iframe", "child", true, "r"), false),
            Reply::Cancel
        );
        assert_eq!(
            auth.challenge("tab", incoming("xhr", "tab", false, "r"), false),
            Reply::Cancel
        );
        port.agent.store(true, Ordering::SeqCst);
        assert_eq!(
            auth.challenge("tab", top("during-batch"), false),
            Reply::Cancel
        );
        port.agent.store(false, Ordering::SeqCst);
        port.hidden.store(true, Ordering::SeqCst);
        assert_eq!(
            auth.challenge("tab", top("unwatched"), false),
            Reply::Cancel
        );
        port.hidden.store(false, Ordering::SeqCst);
        assert_eq!(
            auth.challenge("other-tab", top("unknown-tab"), false),
            Reply::Cancel
        );
        port.stale.store(true, Ordering::SeqCst);
        assert_eq!(auth.challenge("tab", top("stale"), false), Reply::Cancel);
        assert!(port.events().is_empty());
        assert!(auth.pending("tab").is_none());
    }

    #[test]
    fn agent_credentials_answer_every_challenge_first() {
        let (auth, port) = attached();
        for challenge in [
            top("top"),
            incoming("iframe", "child", true, "r"),
            incoming("xhr", "tab", false, "r"),
        ] {
            assert_eq!(auth.challenge("tab", challenge, true), Reply::Configured);
        }
        assert!(port.events().is_empty());
        assert!(auth.pending("tab").is_none());
    }

    #[test]
    fn an_unanswered_prompt_is_cancelled_after_five_minutes() {
        let (auth, port) = attached();
        auth.challenge("tab", top("request-1"), false);
        let challenge = held(&auth);
        let opened = Instant::now();
        assert!(auth
            .lock()
            .expired(
                opened + PROMPT_TIMEOUT - Duration::from_secs(1),
                PROMPT_TIMEOUT
            )
            .is_empty());
        let expired = auth.lock().expired(opened + PROMPT_TIMEOUT, PROMPT_TIMEOUT);
        assert_eq!(
            expired,
            vec![(
                "tab".to_string(),
                challenge.auth_id.clone(),
                "request-1".to_string()
            )]
        );
        assert!(
            auth.pending("tab").is_none(),
            "a timing-out prompt is no longer answerable"
        );
        auth.time_out(expired);
        assert_eq!(port.replies(), vec![("request-1".to_string(), CancelAuth)]);
        assert_eq!(
            port.events().last(),
            Some(&resolved(&challenge, AuthResolvedBy::Timeout))
        );
        assert!(matches!(
            provide(&auth, &challenge),
            Err(PromptError::Stale)
        ));
    }

    #[test]
    fn navigation_ends_a_pending_prompt() {
        let (auth, port) = attached();
        auth.challenge("tab", top("request-1"), false);
        let first = held(&auth);
        auth.challenge("tab", top("request-2"), false);
        let second = held(&auth);
        assert_ne!(first.auth_id, second.auth_id);
        assert_eq!(port.replies(), vec![("request-1".to_string(), CancelAuth)]);
        auth.committed("tab", "tab");
        assert!(auth.pending("tab").is_none());
        assert_eq!(
            port.events()
                .into_iter()
                .filter(|event| matches!(event, ShellEvent::AuthResolved { .. }))
                .collect::<Vec<_>>(),
            vec![
                resolved(&first, AuthResolvedBy::Navigation),
                resolved(&second, AuthResolvedBy::Navigation)
            ]
        );
        assert_eq!(port.replies().len(), 1);
    }

    #[test]
    fn the_main_frame_follows_commits() {
        let (auth, _port) = attached();
        auth.committed("tab", "replacement-main-frame");
        assert_eq!(auth.challenge("tab", top("old-main"), false), Reply::Cancel);
        assert_eq!(
            auth.challenge(
                "tab",
                incoming("new-main", "replacement-main-frame", true, "r"),
                false
            ),
            Reply::Hold
        );
    }

    #[test]
    fn a_vanished_request_is_stale_and_a_failed_reply_can_be_retried() {
        let (auth, port) = attached();
        auth.challenge("tab", top("request-1"), false);
        let vanished = held(&auth);
        *port.fail.lock().unwrap() = Some(AuthError::Gone);
        assert!(matches!(provide(&auth, &vanished), Err(PromptError::Stale)));
        assert_eq!(
            port.events().last(),
            Some(&resolved(&vanished, AuthResolvedBy::Navigation))
        );

        auth.challenge("tab", top("request-2"), false);
        let challenge = held(&auth);
        *port.fail.lock().unwrap() = Some(AuthError::Failed("transport closed".into()));
        let Err(PromptError::Failed(error)) =
            auth.respond("tab", &challenge.auth_id, AuthAnswer::Cancel)
        else {
            panic!("a failed reply is reported");
        };
        assert!(error.contains("transport closed") && !error.contains("s3cret"));
        assert_eq!(held(&auth), challenge);
        auth.respond("tab", &challenge.auth_id, AuthAnswer::Cancel)
            .unwrap();
        assert_eq!(
            port.events().last(),
            Some(&resolved(&challenge, AuthResolvedBy::Cancel))
        );
    }

    #[test]
    fn untrusted_realms_are_capped_and_https_is_not_insecure() {
        let (auth, _port) = attached();
        let mut challenge = top("request-1");
        challenge.origin = "https://secure.test".into();
        challenge.realm = "é".repeat(300);
        auth.challenge("tab", challenge, false);
        let held = held(&auth);
        assert_eq!(held.realm.chars().count(), 256);
        assert!(!held.insecure);
    }

    #[test]
    fn a_rechallenge_while_the_answer_is_in_flight_follows_the_users_answer() {
        let auth = Arc::new(RuntimeAuth::default());
        let port = Arc::new(FakePort::default());
        assert!(auth.attach("tab", Weak::new(), port.clone()));
        auth.challenge("tab", top("request-1"), false);
        let first = held(&auth);
        let racing = auth.clone();
        *port.during_reply.lock().unwrap() = Some(Box::new(move || {
            assert_eq!(
                racing.challenge("tab", top("request-1"), false),
                Reply::Hold
            );
        }));
        provide(&auth, &first).unwrap();
        let retry = held(&auth);
        assert!(
            retry.retry,
            "Chrome re-challenged before the answer returned"
        );
        assert_ne!(retry.auth_id, first.auth_id);
        assert_eq!(
            port.replies(),
            vec![("request-1".to_string(), ProvideCredentials)]
        );
        assert_eq!(
            port.events()
                .into_iter()
                .filter(|event| matches!(event, ShellEvent::AuthResolved { .. }))
                .collect::<Vec<_>>(),
            vec![resolved(&first, AuthResolvedBy::User)]
        );
    }

    #[test]
    fn a_page_committed_while_the_answer_is_in_flight_still_counts_as_answered() {
        let auth = Arc::new(RuntimeAuth::default());
        let port = Arc::new(FakePort::default());
        assert!(auth.attach("tab", Weak::new(), port.clone()));
        auth.challenge("tab", top("request-1"), false);
        let first = held(&auth);
        let racing = auth.clone();
        *port.during_reply.lock().unwrap() = Some(Box::new(move || racing.committed("tab", "tab")));
        provide(&auth, &first).unwrap();
        assert_eq!(
            port.events().last(),
            Some(&resolved(&first, AuthResolvedBy::User))
        );
        assert_eq!(
            port.events()
                .iter()
                .filter(|event| matches!(event, ShellEvent::AuthResolved { .. }))
                .count(),
            1
        );
    }

    #[test]
    fn only_attached_current_tabs_want_auth_requests() {
        let (auth, port) = attached();
        assert!(auth.has_tab("tab"));
        assert!(!auth.has_tab("other-tab"));
        assert!(
            !auth.attach("tab", Weak::new(), port.clone()),
            "the same tab object is attached once"
        );
        port.stale.store(true, Ordering::SeqCst);
        assert!(
            !auth.has_tab("tab"),
            "a replaced connection drops the opt-in"
        );
    }

    fn basic_auth_page(request: &str) -> live::Page {
        if request.starts_with("GET /secret") {
            (
                "401 Unauthorized",
                "WWW-Authenticate: Basic realm=\"Pixel realm\"\r\n",
                "<title>denied</title>BASIC_REQUIRED",
            )
        } else {
            ("200 OK", "", "<title>next</title>next")
        }
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn a_watched_top_level_challenge_is_held_and_cancelled_with_real_chrome() {
        let base = live::serve(basic_auth_page);
        let mut project = live::Project::start();
        let tab = project.tab(&format!("{base}/next"));
        let tab_id = tab.get_target_id().to_string();
        let ownership = project.ownership.clone();
        let _subscriber = project.subscriber();
        let _viewer = project.lease(&tab);
        assert!(wants_document_pattern(&ownership, &tab_id));
        let navigation = live::navigate_in_background(&tab, format!("{base}/secret"));
        let challenge = live::until("a held sign-in prompt", || pending(&ownership, &tab_id));
        assert_eq!(
            (
                challenge.origin.as_str(),
                challenge.realm.as_str(),
                challenge.scheme.as_str(),
                challenge.is_proxy,
                challenge.retry
            ),
            (base.as_str(), "Pixel realm", "basic", false, false)
        );
        respond(&ownership, &tab_id, &challenge.auth_id, AuthAnswer::Cancel).unwrap();
        navigation.join().unwrap();
        live::until("the cancelled sign-in to show the 401 page", || {
            (live::title(&tab) == "denied").then_some(())
        });
        assert!(pending(&ownership, &tab_id).is_none());
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn stopping_a_navigation_ends_its_sign_in_prompt_with_real_chrome() {
        let base = live::serve(basic_auth_page);
        let mut project = live::Project::start();
        let tab = project.tab(&format!("{base}/next"));
        let tab_id = tab.get_target_id().to_string();
        let ownership = project.ownership.clone();
        let _subscriber = project.subscriber();
        let _viewer = project.lease(&tab);
        let navigation = live::navigate_in_background(&tab, format!("{base}/secret"));
        let challenge = live::until("a held sign-in prompt", || pending(&ownership, &tab_id));
        tab.call_method(headless_chrome::protocol::cdp::Page::StopLoading(None))
            .unwrap();
        live::until("the stopped navigation to end the prompt", || {
            pending(&ownership, &tab_id).is_none().then_some(())
        });
        assert!(matches!(
            respond(&ownership, &tab_id, &challenge.auth_id, AuthAnswer::Cancel),
            Err(PromptError::Stale)
        ));
        navigation.join().unwrap();
    }

    #[test]
    fn agent_credentials_answer_each_request_at_most_once() {
        let (auth, port) = attached();
        assert_eq!(
            auth.challenge("tab", top("request-1"), true),
            Reply::Configured
        );
        assert_eq!(
            auth.challenge("tab", top("request-1"), true),
            Reply::Hold,
            "wrong agent credentials fall through to the watching user"
        );
        let prompt = held(&auth);
        assert!(!prompt.retry);
        port.hidden.store(true, Ordering::SeqCst);
        let xhr = || incoming("xhr-1", "tab", false, "Pixel realm");
        assert_eq!(auth.challenge("tab", xhr(), true), Reply::Configured);
        assert_eq!(
            auth.challenge("tab", xhr(), true),
            Reply::Cancel,
            "an unwatched repeat is cancelled instead of looping"
        );
        assert_eq!(
            auth.challenge("tab", top("request-2"), true),
            Reply::Configured
        );
        assert_eq!(auth.challenge("tab", top("request-2"), true), Reply::Cancel);
        assert!(port.replies().is_empty());
        assert_eq!(held(&auth), prompt);
    }

    #[test]
    fn a_stopped_or_failed_navigation_ends_the_pending_prompt() {
        let (auth, port) = attached();
        auth.request_paused("tab", "request-1", Some("network-1"));
        auth.challenge("tab", top("request-1"), false);
        let first = held(&auth);
        auth.stopped("tab", "child-frame");
        assert_eq!(held(&auth), first, "a child frame stopping is not the page");
        auth.stopped("tab", "tab");
        assert!(auth.pending("tab").is_none());
        assert_eq!(
            port.events().last(),
            Some(&resolved(&first, AuthResolvedBy::Navigation))
        );
        auth.request_paused("tab", "request-2", Some("network-2"));
        auth.challenge("tab", top("request-2"), false);
        let second = held(&auth);
        auth.request_failed("tab", "network-other");
        assert_eq!(held(&auth), second);
        auth.request_failed("tab", "network-2");
        assert!(auth.pending("tab").is_none());
        assert_eq!(
            port.events().last(),
            Some(&resolved(&second, AuthResolvedBy::Navigation))
        );
        assert_eq!(
            port.replies(),
            vec![("request-1".to_string(), CancelAuth)],
            "a stopped request is released; a failed one is already gone"
        );
        assert!(matches!(provide(&auth, &second), Err(PromptError::Stale)));
    }

    #[test]
    fn a_proxy_challenge_is_reported_as_a_proxy_sign_in() {
        let event: Fetch::events::AuthRequiredEvent = serde_json::from_value(serde_json::json!({
            "params": {
                "requestId": "interception-job-7.0",
                "request": {
                    "url": "http://site.test/page", "method": "GET", "headers": {},
                    "initialPriority": "VeryHigh", "referrerPolicy": "no-referrer"
                },
                "frameId": "tab",
                "resourceType": "Document",
                "authChallenge": {
                    "source": "Proxy", "origin": "http://proxy.test:3128",
                    "scheme": "basic", "realm": "Corporate proxy"
                }
            }
        }))
        .unwrap();
        let mapped = super::incoming(&event);
        assert_eq!(
            mapped,
            Incoming {
                request_id: "interception-job-7.0".into(),
                frame_id: "tab".into(),
                document: true,
                origin: "http://proxy.test:3128".into(),
                realm: "Corporate proxy".into(),
                scheme: "basic".into(),
                is_proxy: true,
            }
        );
        let (auth, _port) = attached();
        assert_eq!(auth.challenge("tab", mapped, false), Reply::Hold);
        let challenge = held(&auth);
        assert!(challenge.is_proxy && challenge.insecure);
        assert_eq!(challenge.origin, "http://proxy.test:3128");
    }

    #[test]
    fn the_watchdog_cancels_a_forgotten_prompt() {
        let (auth, port) = attached();
        auth.lock().timeout = Some(Duration::from_millis(50));
        auth.challenge("tab", top("request-1"), false);
        let challenge = held(&auth);
        let deadline = Instant::now() + Duration::from_secs(5);
        while port.replies().is_empty() {
            assert!(Instant::now() < deadline, "the watchdog never fired");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(port.replies(), vec![("request-1".to_string(), CancelAuth)]);
        while auth.lock().watching {
            assert!(Instant::now() < deadline, "the idle watchdog never stopped");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            port.events().last(),
            Some(&resolved(&challenge, AuthResolvedBy::Timeout))
        );
        assert!(auth.pending("tab").is_none());
    }

    fn challenged_subresources(request: &str) -> live::Page {
        if request.starts_with("GET /secret") {
            (
                "401 Unauthorized",
                "WWW-Authenticate: Basic realm=\"Probe\"\r\nCache-Control: no-store\r\n",
                "denied",
            )
        } else if request.starts_with("GET /page") {
            (
                "200 OK",
                "Cache-Control: no-store\r\n",
                "<title>page</title><img src=\"/secret-img\"><script src=\"/secret-script\"></script>",
            )
        } else {
            ("200 OK", "", "<title>blank</title>")
        }
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn challenged_subresources_never_hang_a_shell_tab_with_real_chrome() {
        let base = live::serve(challenged_subresources);
        let mut project = live::Project::start();
        let tab = project.tab(&format!("{base}/blank"));
        let _subscriber = project.subscriber();
        let _viewer = project.lease(&tab);
        tab.navigate_to(&format!("{base}/page")).unwrap();
        live::until(
            "the page with challenged subresources to finish loading",
            || {
                let _deadline =
                    CommandDeadlineGuard::local(Instant::now() + Duration::from_millis(500));
                tab.evaluate("document.readyState", false)
                    .ok()
                    .and_then(|result| result.value)
                    .filter(|state| state == "complete")
            },
        );
        let status = {
            let _deadline = CommandDeadlineGuard::local(Instant::now() + Duration::from_secs(5));
            tab.evaluate(
                "new Promise(resolve => { const r = new XMLHttpRequest(); r.open('GET', '/secret-xhr'); r.onloadend = () => resolve(r.status); r.send(); setTimeout(() => resolve('hung'), 4000) })",
                true,
            )
            .unwrap()
            .value
        };
        assert_eq!(
            status,
            Some(serde_json::json!(401)),
            "a challenged XHR gets an answer"
        );
        assert!(pending(&project.ownership, tab.get_target_id()).is_none());
    }
}
