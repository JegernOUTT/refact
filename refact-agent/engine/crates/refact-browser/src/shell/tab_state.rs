use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use headless_chrome::browser::transport::CommandDeadlineGuard;
use headless_chrome::protocol::cdp::{
    types::Event, Network, Page, Security as CdpSecurity, Target::TargetInfo,
};
use headless_chrome::Tab;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use super::events::{
    now_ms, Actor, CertChecks, CloseReason, CreationInitiator, Disposition, Initiator, Owner,
    AgentAccess, Security, SecurityLevel, SecuritySource, ShellEvent, TabPatch, TabState,
};
use super::{favicon, TabInstall};
use crate::tab_gate::{GateUse, TabGate};
use crate::{RuntimeOwnership, TabMeta, WorldManager};

const INTENT_TTL: Duration = Duration::from_secs(15);
const POPUP_TTL: Duration = Duration::from_millis(750);
const MAX_REQUESTS: usize = 8192;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transition {
    Typed,
    Link,
    Bookmark,
    Suggestion,
    Back,
    Forward,
    Reload,
    Other,
}

#[derive(Clone, Debug)]
pub enum HistoryEvent {
    Commit {
        tab_id: String,
        navigation: u64,
        url: String,
        title: String,
        visit_ms: u64,
        transition: Transition,
        actor: Actor,
    },
    Title {
        tab_id: String,
        navigation: u64,
        title: String,
    },
    Closed {
        tab_id: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClosedTab {
    pub url: String,
    pub title: String,
    pub agent_access: AgentAccess,
    entry_id: u64,
}

pub(crate) struct RuntimeTabs {
    state: Mutex<State>,
    history: broadcast::Sender<HistoryEvent>,
    history_sink: std::sync::OnceLock<HistorySink>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Default for RuntimeTabs {
    fn default() -> Self {
        Self {
            state: Mutex::new(State::default()),
            history: broadcast::channel(512).0,
            history_sink: Default::default(),
            worker: Mutex::default(),
        }
    }
}

#[derive(Default)]
struct State {
    epoch: u64,
    tabs: HashMap<String, LiveTab>,
    popups: VecDeque<Popup>,
    closed: VecDeque<ClosedTab>,
    serial: u64,
    icons: favicon::Cache,
    explicit_open: Option<(u64, Instant)>,
}

struct Popup {
    opener: String,
    url: String,
    gesture: bool,
    at: Instant,
}

struct Client {
    tab: Weak<Tab>,
    world: WorldManager,
}

#[derive(Default)]
struct LiveTab {
    client: Option<Client>,
    frame: String,
    url: String,
    title: String,
    load: Load,
    main_request: Option<String>,
    started_by: Option<Actor>,
    committed_loader: String,
    response: Option<CdpSecurity::SecurityState>,
    pending_response: Option<CdpSecurity::SecurityState>,
    visible: Option<(CdpSecurity::SecurityState, bool, bool)>,
    crashed: bool,
    committed: bool,
    navigation: u64,
    recorded: bool,
    history_dirty: bool,
    title_dirty: bool,
    icon: Option<favicon::Image>,
    icon_at: Option<Instant>,
    icon_rev: Option<u64>,
    close: Option<(Instant, CloseReason)>,
    transition: Option<(Instant, Transition)>,
    navigation_intent: Option<Arc<NavigationIntent>>,
    deferred_history: VecDeque<(HistoryEvent, CommitTransition)>,
    pending_creation: Option<(Instant, TabState)>,
    meta: Option<(
        Owner,
        AgentAccess,
        Initiator,
        Option<String>,
        Option<Disposition>,
    )>,
}

#[derive(Default)]
struct Load {
    active: bool,
    loader: String,
    requests: HashMap<String, bool>,
    finished: usize,
    progress: f64,
}

impl Load {
    fn start(&mut self, loader: &str) {
        *self = Self {
            active: true,
            loader: loader.into(),
            progress: 0.1,
            ..Self::default()
        };
    }
    fn request(&mut self, id: &str) {
        if self.requests.len() < MAX_REQUESTS {
            self.requests.entry(id.into()).or_insert(false);
        }
    }
    fn finish(&mut self, id: &str) -> Option<f64> {
        let done = self.requests.get_mut(id)?;
        if *done {
            return None;
        }
        *done = true;
        self.finished += 1;
        let progress = 0.1 + 0.8 * self.finished as f64 / self.requests.len() as f64;
        if progress <= self.progress {
            return None;
        }
        self.progress = progress;
        Some(progress)
    }
}

impl RuntimeTabs {
    fn with_state<T>(&self, epoch: u64, f: impl FnOnce(&mut State) -> T) -> Option<T> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if epoch < state.epoch {
            return None;
        }
        if epoch != state.epoch {
            state.epoch = epoch;
            state.tabs.clear();
            state.popups.clear();
            state.explicit_open = None;
        }
        Some(f(&mut state))
    }

    pub(crate) fn join_worker(&self) {
        if let Some(worker) = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = worker.join();
        }
    }
}

type HistorySink = Box<dyn Fn(HistoryEvent, Option<CommitTransition>) + Send + Sync>;

struct NavigationIntent {
    result: std::sync::OnceLock<Option<(String, Option<String>)>>,
    expires: Instant,
    transition: Transition,
    same_document_url: Option<String>,
}

pub struct CommitTransition {
    intent: Arc<NavigationIntent>,
    frame: String,
    loader: Option<String>,
    url: Option<String>,
}

impl CommitTransition {
    pub fn resolved(&self) -> Option<Transition> {
        let Some(result) = self.intent.result.get() else {
            return (Instant::now() >= self.intent.expires).then_some(Transition::Link);
        };
        Some(match result {
            Some((frame, loader))
                if frame == &self.frame
                    && loader == &self.loader
                    && (loader.is_some() || self.intent.same_document_url == self.url) =>
            {
                self.intent.transition
            }
            _ => Transition::Link,
        })
    }
}

pub fn set_history_sink(ownership: &RuntimeOwnership, sink: HistorySink) {
    let _ = ownership.shell_tabs.history_sink.set(sink);
}

fn emit_commit(
    ownership: &RuntimeOwnership,
    tab: &mut LiveTab,
    mut event: HistoryEvent,
    transition: Option<CommitTransition>,
) {
    if let Some(transition) = transition {
        if let Some(kind) = transition.resolved() {
            if let HistoryEvent::Commit {
                transition, ..
            } = &mut event
            {
                *transition = kind;
            }
        } else {
            if let Some(sink) = ownership.shell_tabs.history_sink.get() {
                sink(
                    event.clone(),
                    Some(CommitTransition {
                        intent: transition.intent.clone(),
                        frame: transition.frame.clone(),
                        loader: transition.loader.clone(),
                        url: transition.url.clone(),
                    }),
                );
            }
            if tab.deferred_history.len() < 16 {
                tab.deferred_history.push_back((event, transition));
            }
            return;
        }
    }
    history_publish(ownership, event);
}

fn flush_history(ownership: &RuntimeOwnership, tab: &mut LiveTab) {
    while let Some(kind) = tab
        .deferred_history
        .front()
        .and_then(|(_, transition)| transition.resolved())
    {
        let (mut event, _) = tab.deferred_history.pop_front().unwrap();
        if let HistoryEvent::Commit {
            transition, ..
        } = &mut event
        {
            *transition = kind;
        }
        let _ = ownership.shell_tabs.history.send(event);
    }
}

fn history_publish(ownership: &RuntimeOwnership, event: HistoryEvent) {
    if let Some(sink) = ownership.shell_tabs.history_sink.get() {
        sink(event.clone(), None);
    }
    let _ = ownership.shell_tabs.history.send(event);
}

pub fn history_events(ownership: &RuntimeOwnership) -> broadcast::Receiver<HistoryEvent> {
    ownership.shell_tabs.history.subscribe()
}

pub fn mark_close(ownership: &RuntimeOwnership, tab_id: &str, reason: CloseReason) {
    ownership
        .shell_tabs
        .with_state(ownership.connection_epoch(), |state| {
            state.tabs.entry(tab_id.into()).or_default().close = Some((Instant::now(), reason));
        });
}

pub fn clear_close(ownership: &RuntimeOwnership, tab_id: &str) {
    ownership
        .shell_tabs
        .with_state(ownership.connection_epoch(), |state| {
            if let Some(tab) = state.tabs.get_mut(tab_id) {
                tab.close = None;
            }
        });
}

pub fn refresh_close(ownership: &RuntimeOwnership, tab_id: &str) {
    ownership
        .shell_tabs
        .with_state(ownership.connection_epoch(), |state| {
            if let Some((at, _)) = state
                .tabs
                .get_mut(tab_id)
                .and_then(|tab| tab.close.as_mut())
            {
                *at = Instant::now();
            }
        });
}

pub fn pending_user_closes(ownership: &RuntimeOwnership) -> usize {
    pending_user_close_ids(ownership).len()
}

pub fn pending_user_close_ids(ownership: &RuntimeOwnership) -> Vec<String> {
    let epoch = ownership.connection_epoch();
    let intents = ownership
        .shell_tabs
        .with_state(epoch, |state| {
            state
                .tabs
                .iter()
                .filter_map(|(id, tab)| match tab.close {
                    Some((at, CloseReason::User)) => Some((id.clone(), at)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    intents
        .into_iter()
        .filter(|(id, at)| {
            at.elapsed() < INTENT_TTL
                || super::dialogs::pending(ownership, id)
                    .is_some_and(|dialog| dialog.kind == super::events::DialogKind::Beforeunload)
        })
        .map(|(id, _)| id)
        .collect()
}

pub fn navigate_with_transition<E>(
    ownership: &RuntimeOwnership,
    tab_id: &str,
    url: &str,
    transition: Transition,
    dispatch: impl FnOnce(Page::Navigate) -> Result<Page::NavigateReturnObject, E>,
) -> Result<Page::NavigateReturnObject, E> {
    let epoch = ownership.connection_epoch();
    let intent = Arc::new(NavigationIntent {
        result: Default::default(),
        expires: Instant::now() + INTENT_TTL,
        transition,
        same_document_url: url::Url::parse(url).ok().map(|url| url.into()),
    });
    ownership.shell_tabs.with_state(epoch, |state| {
        state
            .tabs
            .entry(tab_id.into())
            .or_default()
            .navigation_intent = Some(intent.clone());
    });
    let result = dispatch(Page::Navigate {
        url: url.into(),
        referrer: None,
        transition_Type: None,
        frame_id: None,
        referrer_policy: None,
    });
    let result_meta = result
        .as_ref()
        .ok()
        .filter(|r| r.error_text.is_none() && r.is_download != Some(true))
        .map(|r| (r.frame_id.clone(), r.loader_id.clone()));
    let _ = intent.result.set(result_meta);
    ownership.shell_tabs.with_state(epoch, |state| {
        if let Some(live) = state.tabs.get_mut(tab_id) {
            flush_history(ownership, live);
        }
    });
    result
}

pub fn mark_transition(ownership: &RuntimeOwnership, tab_id: &str, action: Transition) {
    if action != Transition::Typed {
        ownership
            .shell_tabs
            .with_state(ownership.connection_epoch(), |state| {
                state.tabs.entry(tab_id.into()).or_default().transition =
                    Some((Instant::now(), action));
            });
    }
}

pub fn clear_transition(ownership: &RuntimeOwnership, tab_id: &str) {
    ownership
        .shell_tabs
        .with_state(ownership.connection_epoch(), |state| {
            if let Some(tab) = state.tabs.get_mut(tab_id) {
                tab.transition = None;
            }
        });
}

pub fn recent_closed(ownership: &RuntimeOwnership) -> Vec<ClosedTab> {
    ownership
        .shell_tabs
        .with_state(ownership.connection_epoch(), |state| {
            state.closed.iter().cloned().collect()
        })
        .unwrap_or_default()
}

pub fn remove_recent_closed(ownership: &RuntimeOwnership, entry: &ClosedTab) -> bool {
    ownership
        .shell_tabs
        .with_state(ownership.connection_epoch(), |state| {
            let Some(index) = state.closed.iter().position(|item| item == entry) else {
                return false;
            };
            state.closed.remove(index).is_some()
        })
        .unwrap_or(false)
}

pub fn take_recent_closed(ownership: &RuntimeOwnership) -> Option<ClosedTab> {
    ownership
        .shell_tabs
        .with_state(ownership.connection_epoch(), |state| {
            state.closed.pop_front()
        })
        .flatten()
}

pub struct ExplicitOpen<'a> {
    ownership: &'a RuntimeOwnership,
    epoch: u64,
    token: u64,
}

pub fn begin_explicit_open(ownership: &RuntimeOwnership) -> ExplicitOpen<'_> {
    let epoch = ownership.connection_epoch();
    let token = ownership
        .shell_tabs
        .with_state(epoch, |state| {
            state.serial += 1;
            state.explicit_open = Some((state.serial, Instant::now()));
            state.serial
        })
        .unwrap_or_default();
    ExplicitOpen {
        ownership,
        epoch,
        token,
    }
}

impl ExplicitOpen<'_> {
    pub fn publish(&self, info: &TargetInfo) {
        target_created(self.ownership, self.epoch, info);
        self.ownership.shell_tabs.with_state(self.epoch, |state| {
            if let Some(tab) = state.tabs.get_mut(&info.target_id) {
                if let Some((_, snapshot)) = tab.pending_creation.take() {
                    creation(self.ownership, self.epoch, tab, snapshot, None);
                }
            }
        });
    }
}

impl Drop for ExplicitOpen<'_> {
    fn drop(&mut self) {
        self.ownership.shell_tabs.with_state(self.epoch, |state| {
            if state
                .explicit_open
                .is_some_and(|(token, _)| token == self.token)
            {
                state.explicit_open = None;
            }
        });
    }
}

pub fn sync_meta(ownership: &RuntimeOwnership, tab_id: &str, meta: &TabMeta) {
    sync_open_meta(ownership, tab_id, meta, None, None);
}

pub fn sync_open_meta(
    ownership: &RuntimeOwnership,
    tab_id: &str,
    meta: &TabMeta,
    opener: Option<&str>,
    disposition: Option<Disposition>,
) {
    let epoch = ownership.connection_epoch();
    ownership.shell_tabs.with_state(epoch, |state| {
        let tab = state.tabs.entry(tab_id.into()).or_default();
        let owner = Owner {
            name: meta.name.clone(),
            opened_by_chat: meta.opened_by_chat.clone(),
            last_chat: meta.last_chat.clone(),
        };
        let prior = tab.meta.take();
        tab.meta = Some((
            owner.clone(),
            meta.agent_access,
            meta.initiator,
            opener
                .map(str::to_owned)
                .or_else(|| prior.as_ref().and_then(|meta| meta.3.clone())),
            disposition.or_else(|| prior.and_then(|meta| meta.4)),
        ));
        patch(
            ownership,
            epoch,
            tab_id,
            TabPatch {
                owner: Some(owner),
                agent_access: Some(meta.agent_access),
                initiator: (meta.initiator != Initiator::Unknown).then_some(meta.initiator),
                opener_tab_id: opener.map(|id| Some(id.to_owned())),
                ..TabPatch::default()
            },
        );
    });
}

fn patch(o: &RuntimeOwnership, epoch: u64, id: &str, patch: TabPatch) {
    let listed = patch.title.is_some() || patch.url.is_some();
    if let Some(events) = o.shell_events() {
        events.publish_in_epoch(
            epoch,
            ShellEvent::TabUpdated {
                tab_id: id.into(),
                patch,
            },
        );
    }
    if listed {
        crate::changes::notify(crate::changes::BrowserChange::Titles);
    }
}

fn local_host(url: &str) -> bool {
    use url::Host;
    url::Url::parse(url)
        .ok()
        .is_some_and(|url| match url.host() {
            Some(Host::Domain(host)) => {
                host.trim_end_matches('.').eq_ignore_ascii_case("localhost")
            }
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        })
}

fn classify(
    url: &str,
    ignored: bool,
    visible: Option<(CdpSecurity::SecurityState, bool, bool)>,
    response: Option<CdpSecurity::SecurityState>,
) -> Security {
    use CdpSecurity::SecurityState as C;
    use SecurityLevel as L;
    let scheme = url
        .split_once(':')
        .map(|(scheme, _)| scheme)
        .unwrap_or_default();
    let (observed, mixed, cert_error, source) = if let Some((observed, mixed, cert_error)) = visible
    {
        (
            Some(observed),
            mixed,
            cert_error,
            SecuritySource::VisibleState,
        )
    } else if let Some(observed) = response {
        (Some(observed), false, false, SecuritySource::Response)
    } else {
        (None, false, false, SecuritySource::None)
    };
    let level = match scheme {
        "about" | "data" | "blob" | "chrome" | "chrome-extension" | "chrome-untrusted"
        | "devtools" => L::Neutral,
        "http" | "https" if local_host(url) => L::Neutral,
        "http" => L::Insecure,
        "https" if cert_error && ignored => L::Warning,
        "https" if cert_error => L::Insecure,
        "https" if mixed => L::Warning,
        "https" if matches!(observed, Some(C::Insecure | C::InsecureBroken)) => L::Insecure,
        "https" if matches!(observed, Some(C::Secure)) => L::Secure,
        "https" if ignored => L::Warning,
        _ => L::Unknown,
    };
    Security {
        level,
        mixed_content: mixed,
        source,
        cert_checks: if ignored {
            CertChecks::Ignored
        } else {
            CertChecks::On
        },
    }
}

fn security(o: &RuntimeOwnership, tab: &LiveTab) -> Security {
    classify(
        &tab.url,
        o.launch_options().ignore_https_errors,
        tab.visible.clone(),
        tab.response.clone(),
    )
}

fn title_text(text: &str) -> String {
    text.chars().take(1024).collect()
}

fn creation(
    o: &RuntimeOwnership,
    epoch: u64,
    tab: &LiveTab,
    mut snapshot: TabState,
    popup: Option<&Popup>,
) {
    let mut disposition = match (snapshot.opener_tab_id.is_some(), popup.map(|p| p.gesture)) {
        (_, Some(true)) | (false, _) => Disposition::Foreground,
        (true, Some(false)) => Disposition::Popup,
        (true, None) => Disposition::Background,
    };
    snapshot.initiator = if snapshot.opener_tab_id.is_some() {
        Initiator::Page
    } else {
        Initiator::Unknown
    };
    if let Some((owner, access, initiator, opener, requested)) = &tab.meta {
        snapshot.owner = owner.clone();
        snapshot.agent_access = *access;
        if *initiator != Initiator::Unknown {
            snapshot.initiator = *initiator;
        }
        if opener.is_some() {
            snapshot.opener_tab_id = opener.clone();
        }
        if let Some(requested) = requested {
            disposition = *requested;
        }
    }
    snapshot.crashed = tab.crashed;
    snapshot.loading = tab.load.active;
    snapshot.progress = if tab.load.active {
        tab.load.progress
    } else {
        1.0
    };
    let initiator = match snapshot.initiator {
        Initiator::User => CreationInitiator::User,
        Initiator::Agent | Initiator::Unknown => CreationInitiator::Agent,
        Initiator::Page => CreationInitiator::Page,
    };
    if let Some(hub) = o.shell_events() {
        hub.publish_in_epoch(
            epoch,
            ShellEvent::TabCreated {
                opener_tab_id: snapshot.opener_tab_id.clone(),
                tab: snapshot,
                disposition,
                initiator,
            },
        );
    }
    if let Some(wake) = o.shell_adoption_wake() {
        wake.notify_one();
    }
}

fn match_popup(state: &mut State, opener: &str, url: &str) -> Option<Popup> {
    state.popups.retain(|p| p.at.elapsed() < POPUP_TTL);
    let matching = state.popups.iter().position(|p| {
        p.opener == opener
            && (p.url == url || p.url.is_empty() || url.is_empty() || url == "about:blank")
    })?;
    state.popups.remove(matching)
}

pub fn target_created(o: &RuntimeOwnership, epoch: u64, info: &TargetInfo) {
    if info.Type != "page" || !o.is_connection_epoch(epoch) {
        return;
    }
    o.shell_tabs.with_state(epoch, |state| {
        if o.shell_events()
            .is_some_and(|hub| hub.tab(&info.target_id).is_some())
        {
            return;
        }
        let popup = info
            .opener_id
            .as_deref()
            .and_then(|opener| match_popup(state, opener, &info.url));
        let hold_explicit = info.opener_id.is_none()
            && state
                .explicit_open
                .is_some_and(|(_, at)| at.elapsed() < Duration::from_secs(2));
        let tab = state.tabs.entry(info.target_id.clone()).or_default();
        if tab.pending_creation.is_some() {
            return;
        }
        if !tab.committed {
            tab.url = info.url.chars().take(8192).collect();
        }
        tab.title = title_text(&info.title);
        let mut snapshot = TabState::new(&info.target_id);
        snapshot.url.clone_from(&tab.url);
        snapshot.title.clone_from(&tab.title);
        snapshot.opener_tab_id = info.opener_id.clone();
        snapshot.security = security(o, tab);
        if (popup.is_none() && info.opener_id.is_some()) || (hold_explicit && tab.meta.is_none()) {
            tab.pending_creation = Some((Instant::now(), snapshot));
        } else {
            creation(o, epoch, tab, snapshot, popup.as_ref());
        }
    });
}

pub fn target_changed(o: &RuntimeOwnership, epoch: u64, info: &TargetInfo) {
    if info.Type != "page" || !o.is_connection_epoch(epoch) {
        return;
    }
    target_created(o, epoch, info);
    o.shell_tabs.with_state(epoch, |state| {
        let Some(tab) = state.tabs.get_mut(&info.target_id) else {
            return;
        };
        let url: String = info.url.chars().take(8192).collect();
        if tab.committed && tab.url != url {
            return;
        }
        let url_changed = !tab.committed && tab.url != url;
        let title = title_text(&info.title);
        if tab.title == title && !url_changed {
            return;
        }
        if url_changed {
            tab.url = url;
        }
        tab.title = title.clone();
        if let Some((_, snapshot)) = &mut tab.pending_creation {
            snapshot.url.clone_from(&tab.url);
            snapshot.title.clone_from(&tab.title);
        }
        patch(
            o,
            epoch,
            &info.target_id,
            TabPatch {
                url: url_changed.then(|| tab.url.clone()),
                title: Some(title.clone()),
                security: url_changed.then(|| security(o, tab)),
                ..TabPatch::default()
            },
        );
        if tab.recorded && !title.is_empty() {
            history_publish(
                o,
                HistoryEvent::Title {
                    tab_id: info.target_id.clone(),
                    navigation: tab.navigation,
                    title,
                },
            );
        }
    });
}

fn publish_title(o: &RuntimeOwnership, epoch: u64, id: &str, live: &mut LiveTab, title: String) {
    if live.title == title {
        return;
    }
    live.title.clone_from(&title);
    patch(
        o,
        epoch,
        id,
        TabPatch {
            title: Some(title.clone()),
            ..TabPatch::default()
        },
    );
    if live.recorded && !title.is_empty() {
        history_publish(
            o,
            HistoryEvent::Title {
                tab_id: id.into(),
                navigation: live.navigation,
                title,
            },
        );
    }
}

fn close_reason(tab: &LiveTab, snapshot: Option<&TabState>) -> CloseReason {
    tab.close
        .filter(|(at, _)| at.elapsed() < INTENT_TTL)
        .map(|(_, reason)| reason)
        .unwrap_or_else(|| {
            if tab.crashed || snapshot.is_some_and(|tab| tab.crashed) {
                CloseReason::Crashed
            } else if snapshot.is_some_and(|tab| tab.opener_tab_id.is_some()) {
                CloseReason::Page
            } else {
                CloseReason::Unknown
            }
        })
}

pub fn target_destroyed(o: &RuntimeOwnership, epoch: u64, id: &str) {
    if !o.is_connection_epoch(epoch) {
        return;
    }
    o.shell_tabs.with_state(epoch, |state| {
        let tab = state.tabs.remove(id);
        let hub = o.shell_events();
        let snapshot = hub.and_then(|events| events.tab(id));
        if tab.is_none() && snapshot.is_none() {
            return;
        }
        let tab = tab.unwrap_or_default();
        let reason = close_reason(&tab, snapshot.as_ref());
        if reason == CloseReason::User {
            let snapshot = snapshot.as_ref();
            state.serial += 1;
            state.closed.push_front(ClosedTab {
                url: if !tab.committed && tab.url.is_empty() {
                    snapshot.map_or_else(|| "about:blank".to_owned(), |tab| tab.url.clone())
                } else {
                    tab.url
                },
                title: if tab.committed || !tab.title.is_empty() {
                    tab.title
                } else {
                    snapshot.map_or_else(String::new, |tab| tab.title.clone())
                },
                agent_access: tab.meta.as_ref().map_or_else(
                    || snapshot.map_or(AgentAccess::Shared, |tab| tab.agent_access),
                    |meta| meta.1,
                ),
                entry_id: state.serial,
            });
            state.closed.truncate(25);
        }
        if let (Some(hub), Some(_)) = (hub, snapshot) {
            hub.publish_in_epoch(
                epoch,
                ShellEvent::TabClosed {
                    tab_id: id.to_owned(),
                    reason,
                },
            );
        }
        history_publish(
            o,
            HistoryEvent::Closed {
                tab_id: id.into(),
            },
        );
    });
}

pub fn target_crashed(o: &RuntimeOwnership, epoch: u64, id: &str) {
    if !o.is_connection_epoch(epoch) {
        return;
    }
    o.shell_tabs.with_state(epoch, |state| {
        if let Some(tab) = state.tabs.get_mut(id) {
            tab.crashed = true;
            tab.load.active = false;
            patch(
                o,
                epoch,
                id,
                TabPatch {
                    crashed: Some(true),
                    loading: Some(false),
                    progress: Some(1.0),
                    ..TabPatch::default()
                },
            );
        }
    });
}

fn actor(o: &RuntimeOwnership, id: &str, gate: Option<&TabGate>) -> Actor {
    if gate.is_some_and(|g| g.holder() == Some(GateUse::Tool)) || o.shell_journal().agent_active(id)
    {
        Actor::Agent
    } else {
        Actor::User
    }
}

fn begin_load(tab: &mut LiveTab, loader: &str, new_actor: Actor) {
    tab.load.start(loader);
    tab.started_by = Some(new_actor);
    tab.pending_response = None;
    tab.main_request = None;
}

fn loading_patch(tab: &LiveTab) -> TabPatch {
    TabPatch {
        loading: Some(true),
        progress: Some(tab.load.progress),
        ..TabPatch::default()
    }
}

fn commit(
    o: &RuntimeOwnership,
    epoch: u64,
    id: &str,
    tab: &mut LiveTab,
    url: String,
    failed: bool,
    new_document: bool,
    who: Actor,
) {
    let changed = tab.url != url;
    let web_origin = |url: &str| {
        url::Url::parse(url)
            .ok()
            .filter(|u| matches!(u.scheme(), "http" | "https"))
            .map(|u| u.origin())
    };
    let clear_icon = tab.icon_rev.is_some() && web_origin(&tab.url) != web_origin(&url);
    if clear_icon {
        tab.icon = None;
        tab.icon_rev = None;
    }
    if new_document || changed {
        tab.icon_at = None;
    }
    tab.url = url;
    tab.committed = true;
    if changed && new_document {
        tab.title.clear();
    }
    let transition = tab
        .transition
        .take()
        .filter(|(at, _)| at.elapsed() < INTENT_TTL)
        .map_or(Transition::Link, |(_, kind)| kind);
    tab.recorded = (!failed && (new_document || changed)) && !tab.url.is_empty();
    if tab.recorded {
        let receipt = tab
            .navigation_intent
            .as_ref()
            .filter(|intent| Instant::now() < intent.expires)
            .map(|intent| CommitTransition {
                intent: intent.clone(),
                frame: tab.frame.clone(),
                loader: new_document.then(|| tab.committed_loader.clone()),
                url: (!new_document).then(|| tab.url.clone()),
            });
        let event = HistoryEvent::Commit {
            tab_id: id.into(),
            navigation: tab.navigation,
            url: tab.url.clone(),
            title: tab.title.clone(),
            visit_ms: now_ms(),
            transition,
            actor: tab.started_by.take().unwrap_or(who),
        };
        emit_commit(o, tab, event, receipt);
    }
    tab.started_by = None;
    tab.history_dirty = true;
    tab.crashed = false;
    patch(
        o,
        epoch,
        id,
        TabPatch {
            url: Some(tab.url.clone()),
            title: (changed && new_document).then(String::new),
            crashed: Some(false),
            security: Some(security(o, tab)),
            favicon_rev: clear_icon.then_some(None),
            ..TabPatch::default()
        },
    );
}

fn event(o: &RuntimeOwnership, epoch: u64, id: &str, gate: Option<&TabGate>, event: &Event) {
    if let Event::InspectorTargetCrashed(_) = event {
        target_crashed(o, epoch, id);
        return;
    }
    o.shell_tabs.with_state(epoch, |state| {
        if let Event::PageWindowOpen(e) = event {
            state.popups.push_back(Popup {
                opener: id.into(),
                url: e.params.url.chars().take(8192).collect(),
                gesture: e.params.user_gesture,
                at: Instant::now(),
            });
            if state.popups.len() > 64 {
                state.popups.pop_front();
            }
            return;
        }
        let Some(tab) = state.tabs.get_mut(id) else {
            return;
        };
        let update = match event {
            Event::PageFrameStartedNavigating(e)
                if e.params.frame_id == tab.frame
                    && !e.params.loader_id.is_empty()
                    && e.params.loader_id != tab.committed_loader
                    && e.params.loader_id != tab.load.loader =>
            {
                begin_load(tab, &e.params.loader_id, actor(o, id, gate));
                loading_patch(tab)
            }
            Event::PageFrameStartedLoading(e)
                if e.params.frame_id == tab.frame && !tab.load.active =>
            {
                begin_load(tab, "", actor(o, id, gate));
                loading_patch(tab)
            }
            Event::NetworkRequestWillBeSent(e) => {
                let p = &e.params;
                if p.frame_id.as_deref() != Some(&tab.frame) || p.loader_id.is_empty() {
                    return;
                }
                let document = p.Type == Some(Network::ResourceType::Document);
                let reset = document
                    && (!tab.load.active
                        || (!tab.load.loader.is_empty() && tab.load.loader != p.loader_id));
                if reset {
                    begin_load(tab, &p.loader_id, actor(o, id, gate));
                }
                if document {
                    tab.main_request = Some(p.request_id.clone());
                    tab.load.loader.clone_from(&p.loader_id);
                }
                if tab.load.active && tab.load.loader == p.loader_id {
                    tab.load.request(&p.request_id);
                }
                if reset {
                    loading_patch(tab)
                } else {
                    return;
                }
            }
            Event::NetworkLoadingFinished(e) if tab.load.active => {
                let Some(progress) = tab.load.finish(&e.params.request_id) else {
                    return;
                };
                TabPatch {
                    progress: Some(progress),
                    ..TabPatch::default()
                }
            }
            Event::NetworkLoadingFailed(e) if tab.load.active => {
                if tab.main_request.as_deref() == Some(&e.params.request_id) {
                    tab.transition = None;
                    tab.pending_response = None;
                }
                let Some(progress) = tab.load.finish(&e.params.request_id) else {
                    return;
                };
                TabPatch {
                    progress: Some(progress),
                    ..TabPatch::default()
                }
            }
            Event::NetworkResponseReceived(e)
                if e.params.Type == Network::ResourceType::Document
                    && e.params.frame_id.as_deref() == Some(&tab.frame) =>
            {
                if e.params.loader_id != tab.committed_loader {
                    if e.params.loader_id == tab.load.loader {
                        tab.pending_response = Some(e.params.response.security_state.clone());
                    }
                    return;
                }
                tab.response = Some(e.params.response.security_state.clone());
                TabPatch {
                    security: Some(security(o, tab)),
                    ..TabPatch::default()
                }
            }
            Event::PageFrameNavigated(e) if e.params.frame.parent_id.is_none() => {
                let frame = &e.params.frame;
                tab.frame.clone_from(&frame.id);
                if tab.load.loader != frame.loader_id {
                    begin_load(tab, &frame.loader_id, actor(o, id, gate));
                    patch(o, epoch, id, loading_patch(tab));
                }
                tab.committed_loader.clone_from(&frame.loader_id);
                tab.visible = None;
                let failed =
                    frame.unreachable_url.is_some() || frame.url.starts_with("chrome-error:");
                tab.response = tab.pending_response.take().filter(|_| !failed);
                state.serial += 1;
                tab.navigation = state.serial;
                let url = crate::world::bounded_url(
                    frame.unreachable_url.as_deref().unwrap_or(&frame.url),
                    frame.url_fragment.as_deref(),
                )
                .to_string();
                commit(o, epoch, id, tab, url, failed, true, actor(o, id, gate));
                return;
            }
            Event::PageNavigatedWithinDocument(e) if e.params.frame_id == tab.frame => {
                let url = e.params.url.chars().take(8192).collect();
                if tab.url == url {
                    tab.history_dirty = true;
                    return;
                }
                state.serial += 1;
                tab.navigation = state.serial;
                commit(o, epoch, id, tab, url, false, false, actor(o, id, gate));
                return;
            }
            Event::PageFrameStoppedLoading(e) if e.params.frame_id == tab.frame => finish_load(tab),
            Event::PageLifecycleEvent(e)
                if e.params.frame_id == tab.frame
                    && e.params.loader_id == tab.load.loader
                    && e.params.name == "load" =>
            {
                finish_load(tab)
            }
            Event::VisibleSecurityStateChanged(e)
                if !tab.committed_loader.is_empty() && tab.load.loader == tab.committed_loader =>
            {
                let visible = &e.params.visible_security_state;
                let mixed = visible
                    .security_state_issue_ids
                    .iter()
                    .any(|code| code.contains("mixed-content"));
                let cert_error = visible
                    .certificate_security_state
                    .as_ref()
                    .is_some_and(|cert| cert.certificate_network_error.is_some());
                tab.visible = Some((visible.security_state.clone(), mixed, cert_error));
                TabPatch {
                    security: Some(security(o, tab)),
                    ..TabPatch::default()
                }
            }
            Event::InspectorTargetReloadedAfterCrash(_) => {
                tab.crashed = false;
                TabPatch {
                    crashed: Some(false),
                    ..TabPatch::default()
                }
            }
            _ => return,
        };
        patch(o, epoch, id, update);
    });
}

fn finish_load(tab: &mut LiveTab) -> TabPatch {
    if tab.load.active {
        tab.icon_at = None;
        tab.title_dirty = true;
    }
    tab.load.active = false;
    tab.load.progress = 1.0;
    tab.load.requests.clear();
    TabPatch {
        progress: Some(1.0),
        loading: Some(false),
        ..TabPatch::default()
    }
}

pub fn install(context: &TabInstall<'_>) -> Result<(), String> {
    let TabInstall {
        ownership,
        tab,
        world,
        gate,
        epoch,
    } = *context;
    let id = tab.get_target_id().to_owned();
    let weak = Arc::downgrade(ownership);
    let weak_gate = Arc::downgrade(gate);
    let listener_id = id.clone();
    ownership.shell_tabs.with_state(epoch, |state| {
        let live = state.tabs.entry(id.clone()).or_default();
        live.client = Some(Client {
            tab: Arc::downgrade(tab),
            world: world.clone(),
        });
    });
    tab.add_event_listener(Arc::new(move |evt: &Event| {
        let Some(owner) = weak.upgrade().filter(|o| o.is_connection_epoch(epoch)) else {
            return;
        };
        event(
            &owner,
            epoch,
            &listener_id,
            weak_gate.upgrade().as_deref(),
            evt,
        );
    }))
    .map_err(|e| e.to_string())?;
    let _deadline = CommandDeadlineGuard::local(Instant::now() + Duration::from_millis(750));
    if let Ok(tree) = tab.call_method(Page::GetFrameTree(None)) {
        let frame = tree.frame_tree.frame;
        ownership.shell_tabs.with_state(epoch, |state| {
            let live = state.tabs.entry(id.clone()).or_default();
            if live.frame.is_empty() {
                live.frame = frame.id;
                live.url = crate::world::bounded_url(&frame.url, frame.url_fragment.as_deref())
                    .to_string();
                live.committed_loader.clone_from(&frame.loader_id);
                live.load.loader = frame.loader_id;
                live.history_dirty = true;
                live.title_dirty = true;
                patch(
                    ownership,
                    epoch,
                    &id,
                    TabPatch {
                        url: Some(live.url.clone()),
                        security: Some(security(ownership, live)),
                        ..TabPatch::default()
                    },
                );
            }
        });
    }
    let _ = tab.call_method(Page::SetLifecycleEventsEnabled {
        enabled: true,
    });
    let _ = tab.call_method(CdpSecurity::Enable(None));
    let _ = tab.call_method(headless_chrome::protocol::cdp::Inspector::Enable(None));
    Ok(())
}

pub(crate) fn tick(o: &Arc<RuntimeOwnership>, epoch: u64) {
    o.shell_tabs.with_state(epoch, |state| {
        let pending: Vec<_> = state
            .tabs
            .iter()
            .filter_map(|(id, tab)| {
                tab.pending_creation.as_ref().map(|(_, s)| {
                    (
                        id.clone(),
                        s.opener_tab_id.clone().unwrap_or_default(),
                        s.url.clone(),
                    )
                })
            })
            .collect();
        for (id, opener, url) in pending {
            let popup = match_popup(state, &opener, &url);
            let explicit_pending = opener.is_empty()
                && state
                    .explicit_open
                    .is_some_and(|(_, at)| at.elapsed() < Duration::from_secs(2));
            let tab = state.tabs.get_mut(&id).unwrap();
            if explicit_pending && tab.meta.is_none() {
                continue;
            }
            if tab.meta.is_some()
                || popup.is_some()
                || tab
                    .pending_creation
                    .as_ref()
                    .is_some_and(|(at, _)| at.elapsed() >= Duration::from_millis(120))
            {
                let (_, mut snapshot) = tab.pending_creation.take().unwrap();
                snapshot.url.clone_from(&tab.url);
                snapshot.title.clone_from(&tab.title);
                snapshot.security = security(o, tab);
                creation(o, epoch, tab, snapshot, popup.as_ref());
            }
        }
    });
    let mut worker = o
        .shell_tabs
        .worker
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if worker.as_ref().is_some_and(|w| !w.is_finished()) {
        return;
    }
    if let Some(done) = worker.take() {
        let _ = done.join();
    }
    let subscribed = o
        .shell_events()
        .is_some_and(|hub| hub.subscriber_count() > 0);
    let task = o
        .shell_tabs
        .with_state(epoch, |state| {
            let (id, tab) = state
                .tabs
                .iter_mut()
                .filter(|(_, tab)| {
                    tab.client.is_some()
                        && tab.pending_creation.is_none()
                        && (tab.history_dirty || tab.title_dirty || icon_due(tab, subscribed))
                })
                .min_by_key(|(_, tab)| (!tab.history_dirty, !tab.title_dirty, tab.icon_at))?;
            let c = tab.client.as_ref()?;
            let client = c.tab.upgrade()?;
            let history = std::mem::take(&mut tab.history_dirty);
            let title = std::mem::take(&mut tab.title_dirty);
            let icon = icon_due(tab, subscribed);
            if icon {
                tab.icon_at = Some(Instant::now());
            }
            Some((
                id.clone(),
                tab.navigation,
                client,
                c.world.clone(),
                tab.frame.clone(),
                tab.url.clone(),
                history,
                title,
                icon,
            ))
        })
        .flatten();
    let Some((id, navigation, tab, world, frame, url, history, title, icon)) = task else {
        return;
    };
    let owner = Arc::downgrade(o);
    *worker = std::thread::Builder::new()
        .name("browser-shell-tab-state".into())
        .spawn(move || {
            let _deadline =
                CommandDeadlineGuard::local(Instant::now() + Duration::from_millis(500));
            if history {
                let result = tab.call_method(Page::GetNavigationHistory(None));
                if let (Ok(history), Some(o)) = (
                    result,
                    owner.upgrade().filter(|o| o.is_connection_epoch(epoch)),
                ) {
                    o.shell_tabs.with_state(epoch, |state| {
                        if state
                            .tabs
                            .get(&id)
                            .is_some_and(|t| t.navigation == navigation)
                        {
                            patch(
                                &o,
                                epoch,
                                &id,
                                TabPatch {
                                    can_go_back: Some(history.current_index > 0),
                                    can_go_forward: Some(
                                        (history.current_index as usize) + 1
                                            < history.entries.len(),
                                    ),
                                    ..TabPatch::default()
                                },
                            );
                        }
                    });
                }
            }
            drop(_deadline);
            if title {
                let _deadline = CommandDeadlineGuard::local(Instant::now() + Duration::from_millis(500));
                if let (Ok(result), Some(o)) = (
                    world.eval_in_utility(&tab, "({ url: location.href.slice(0, 8192), title: document.title.slice(0, 1024) })"),
                    owner.upgrade().filter(|o| o.is_connection_epoch(epoch)),
                ) {
                    if let Some(title) = result.get("title").and_then(serde_json::Value::as_str) {
                        o.shell_tabs.with_state(epoch, |state| {
                            let Some(live) = state.tabs.get_mut(&id).filter(|live| {
                                live.navigation == navigation && !live.load.active
                                    && result.get("url").and_then(serde_json::Value::as_str) == Some(live.url.as_str())
                            }) else { return; };
                            publish_title(&o, epoch, &id, live, title_text(title));
                        });
                    }
                }
            }
            if !icon {
                return;
            }
            let _deadline = CommandDeadlineGuard::local(Instant::now() + Duration::from_secs(2));
            let Some(o) = owner.upgrade().filter(|o| o.is_connection_epoch(epoch)) else {
                return;
            };
            if !o
                .shell_events()
                .is_some_and(|hub| hub.subscriber_count() > 0)
            {
                return;
            }
            let result = favicon::discover(&tab, &world, &frame, &url);
            if !o.is_connection_epoch(epoch) {
                return;
            }
            o.shell_tabs.with_state(epoch, |state| {
                let Some(live) = state
                    .tabs
                    .get_mut(&id)
                    .filter(|t| t.navigation == navigation && t.url == url && !t.load.active)
                else {
                    return;
                };
                let Ok(icon) = result else {
                    return;
                };
                let icon = icon.map(|(key, image)| state.icons.intern(key, image));
                if live.icon == icon {
                    return;
                }
                state.serial += 1;
                live.icon = icon;
                live.icon_rev = live.icon.as_ref().map(|_| state.serial);
                patch(
                    &o,
                    epoch,
                    &id,
                    TabPatch {
                        favicon_rev: Some(live.icon_rev),
                        ..TabPatch::default()
                    },
                );
            });
        })
        .ok();
}

fn icon_due(tab: &LiveTab, subscribed: bool) -> bool {
    subscribed
        && !tab.load.active
        && !tab.crashed
        && (tab.url.starts_with("http:") || tab.url.starts_with("https:"))
        && tab
            .icon_at
            .is_none_or(|at| at.elapsed() >= Duration::from_secs(30))
}

pub(crate) fn icon(ownership: &RuntimeOwnership, id: &str) -> Option<favicon::Image> {
    if !ownership.is_current_generation() {
        return None;
    }
    ownership
        .shell_tabs
        .with_state(ownership.connection_epoch(), |state| {
            state.tabs.get(id).and_then(|tab| tab.icon.clone())
        })
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BrowserLaunchOptions, BrowserRuntime};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[test]
    fn progress_only_advances_for_distinct_finished_requests() {
        let mut load = Load::default();
        load.start("a");
        load.request("first");
        load.request("first");
        load.request("second");
        assert_eq!(load.finish("first"), Some(0.5));
        assert_eq!(load.finish("first"), None);
        for id in ["third", "fourth", "fifth"] {
            load.request(id);
        }
        assert_eq!(load.finish("second"), None);
        assert_eq!(load.finish("old-loader"), None);
        assert_eq!(load.progress, 0.5);
        assert!(load.finish("third").unwrap() > 0.5);
        load.start("b");
        assert_eq!(load.progress, 0.1);
        assert_eq!(load.finish("fourth"), None);
    }

    #[test]
    fn security_prefers_visible_state_and_distinguishes_ignored_unknown_and_local() {
        use CdpSecurity::SecurityState as C;
        let secure = "https://website.example/";
        assert_eq!(
            classify(secure, true, None, None).level,
            SecurityLevel::Warning
        );
        assert_eq!(
            classify(secure, false, None, None).level,
            SecurityLevel::Unknown
        );
        assert_eq!(
            classify(secure, false, None, Some(C::Secure)).source,
            SecuritySource::Response
        );
        let mixed = classify(
            secure,
            true,
            Some((C::Insecure, true, false)),
            Some(C::Secure),
        );
        assert_eq!(
            mixed,
            Security {
                level: SecurityLevel::Warning,
                mixed_content: true,
                source: SecuritySource::VisibleState,
                cert_checks: CertChecks::Ignored
            }
        );
        assert_eq!(
            classify(secure, true, Some((C::Secure, false, false)), None).level,
            SecurityLevel::Secure
        );
        assert_eq!(
            classify(secure, true, None, Some(C::Secure)).level,
            SecurityLevel::Secure
        );
        assert_eq!(
            classify(secure, true, Some((C::Insecure, false, true)), None).level,
            SecurityLevel::Warning
        );
        assert_eq!(
            classify(secure, false, Some((C::Insecure, false, true)), None).level,
            SecurityLevel::Insecure
        );
        assert_eq!(
            classify("http://[::1]:1234/", true, None, None).level,
            SecurityLevel::Neutral
        );
        assert_eq!(
            classify("http://127.0.0.1.example/", true, None, None).level,
            SecurityLevel::Insecure
        );
    }

    const ICON: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"><rect width="1" height="1"/></svg>"#;
    const PROGRESS: &str = include_str!("../../../../tests/browser_fixtures/shell-progress.html");
    const FAVICON: &str = include_str!("../../../../tests/browser_fixtures/shell-favicon.html");

    struct Fixture {
        base: String,
        stop: Arc<AtomicBool>,
        release: Arc<AtomicBool>,
        icon_fetch: Arc<AtomicUsize>,
        thread: Option<JoinHandle<()>>,
    }

    impl Fixture {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let stop = Arc::new(AtomicBool::new(false));
            let release = Arc::new(AtomicBool::new(false));
            let icon_fetch = Arc::new(AtomicUsize::new(0));
            let (stopped, released, fetches) = (stop.clone(), release.clone(), icon_fetch.clone());
            let thread = std::thread::spawn(move || {
                let mut requests = Vec::new();
                while !stopped.load(Ordering::Relaxed) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    };
                    let released = released.clone();
                    let fetches = fetches.clone();
                    requests.push(std::thread::spawn(move || {
                        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                        stream.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
                        let mut request = Vec::new();
                        let mut buf = [0u8; 2048];
                        while !request.ends_with(b"\r\n\r\n") && request.len() < 8192 {
                            let Ok(n) = stream.read(&mut buf) else { return; };
                            if n == 0 { return; }
                            request.extend_from_slice(&buf[..n]);
                        }
                        let text = String::from_utf8_lossy(&request);
                        let path = text.split_whitespace().nth(1).unwrap_or_default();
                        let oversized = "x".repeat(256 * 1024 + 1);
                        let (status, mime, body) = match path {
                            "/progress" => ("200 OK", "text/html", PROGRESS),
                            "/favicon-page" => ("200 OK", "text/html", FAVICON),
                            "/second" => ("200 OK", "text/html", "<!doctype html><title>Shell second page</title>"),
                            "/client-redirect" => ("200 OK", "text/html", "<!doctype html><script>location.href='/second'</script>"),
                            "/server-redirect" => {
                                let _ = write!(stream, "HTTP/1.1 302 Found\r\nLocation: /client-redirect\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                                return;
                            }
                            "/oversized.svg" => ("200 OK", "image/svg+xml", oversized.as_str()),
                            "/icon.svg" => {
                                fetches.fetch_add(1, Ordering::Relaxed);
                                ("200 OK", "image/svg+xml", ICON)
                            }
                            "/slow.svg" => {
                                let deadline = Instant::now() + Duration::from_secs(5);
                                while !released.load(Ordering::Relaxed) && Instant::now() < deadline {
                                    std::thread::sleep(Duration::from_millis(5));
                                }
                                ("200 OK", "image/svg+xml", ICON)
                            }
                            _ => ("404 Not Found", "text/plain", "Not found"),
                        };
                        let _ = write!(stream, "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    }));
                }
                for request in requests {
                    request.join().unwrap();
                }
            });
            Self {
                base,
                stop,
                release,
                icon_fetch,
                thread: Some(thread),
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.release.store(true, Ordering::Relaxed);
            self.stop.store(true, Ordering::Relaxed);
            self.thread.take().unwrap().join().unwrap();
        }
    }

    fn until<T>(mut f: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if let Some(value) = f() {
                return value;
            }
            assert!(
                Instant::now() < deadline,
                "Chrome shell state did not reach expected value"
            );
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    fn browser(profile: &std::path::Path) -> BrowserRuntime {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let mut runtime = BrowserRuntime::launch(
            profile.into(),
            BrowserLaunchOptions {
                headless: true,
                ..Default::default()
            },
        )
        .unwrap();
        runtime
            .start_project_shell(
                Arc::new(AtomicBool::new(false)),
                Arc::new(tokio::sync::Notify::new()),
            )
            .unwrap();
        crate::setup_recording_for_runtime(&mut runtime).unwrap();
        runtime
    }

    fn cdp(method: &str, params: serde_json::Value) -> Event {
        serde_json::from_value(serde_json::json!({"method":method,"params":params})).unwrap()
    }

    fn response(loader: &str, url: &str, security: &str) -> Event {
        cdp(
            "Network.responseReceived",
            serde_json::json!({"frameId":"main", "requestId":loader,
            "loaderId":loader, "timestamp":0, "type":"Document", "hasExtraInfo":false,
            "response":{"url":url,"headers":{},"securityState":security}}),
        )
    }

    fn navigate_event(loader: &str, url: &str) -> Event {
        cdp(
            "Page.frameNavigated",
            serde_json::json!({"type":"Navigation", "frame": {
            "id":"main", "loaderId":loader, "url":url, "secureContextType":"Secure",
            "crossOriginIsolatedContextType":"NotIsolated", "gatedAPIFeatures":[]}}),
        )
    }

    fn fake_target(owner: &RuntimeOwnership, id: &str, url: &str) {
        target_created(
            owner,
            0,
            &serde_json::from_value(serde_json::json!({
                "targetId":id, "type":"page", "url":url, "title":"Old title"
            }))
            .unwrap(),
        );
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_hub_orders_provisional_security_and_commit() {
        let dir = tempfile::tempdir().unwrap();
        let rt = browser(dir.path());
        let owner = &rt.ownership;
        let hub = owner.shell_events().unwrap();
        let old = "https://old.test/";
        let new = "https://new.test/";
        let id = "security-order";
        fake_target(owner, id, old);
        event(owner, 0, id, None, &navigate_event("old", old));
        event(owner, 0, id, None, &response("old", old, "secure"));
        event(
            owner,
            0,
            id,
            None,
            &cdp(
                "Page.frameStoppedLoading",
                serde_json::json!({"frameId":"main"}),
            ),
        );
        until(|| {
            hub.tab(id)
                .filter(|tab| !tab.loading && tab.security.level == SecurityLevel::Secure)
        });
        let (mut cursor, _) = hub.begin(None);
        event(
            owner,
            0,
            id,
            None,
            &cdp(
                "Page.frameStartedNavigating",
                serde_json::json!({
                    "frameId":"main", "loaderId":"pending", "url":new, "navigationType":"differentDocument"
                }),
            ),
        );
        owner.shell_tabs.with_state(0, |state| {
            state.tabs.get_mut(id).unwrap().main_request = Some("pending".into());
        });
        event(owner, 0, id, None, &response("pending", new, "insecure"));
        event(
            owner,
            0,
            id,
            None,
            &cdp(
                "Security.visibleSecurityStateChanged",
                serde_json::json!({
                    "visibleSecurityState":{"securityState":"insecure","securityStateIssueIds":[]}
                }),
            ),
        );
        until(|| hub.tab(id).filter(|tab| tab.loading));
        let observed = hub.tab(id).unwrap();
        assert_eq!(
            (observed.url.as_str(), observed.security.level),
            (old, SecurityLevel::Secure)
        );
        event(
            owner,
            0,
            id,
            None,
            &cdp(
                "Network.loadingFailed",
                serde_json::json!({
                    "requestId":"pending","timestamp":0,"type":"Document","canceled":true
                }),
            ),
        );
        assert_eq!(hub.tab(id).unwrap().security.level, SecurityLevel::Secure);
        owner.shell_tabs.with_state(0, |state| {
            begin_load(state.tabs.get_mut(id).unwrap(), "next", Actor::User)
        });
        event(owner, 0, id, None, &response("next", new, "insecure"));
        event(owner, 0, id, None, &navigate_event("next", new));
        let commit = until(|| loop {
            match hub.next(&mut cursor) {
                super::super::events::Read::Event(e) => {
                    if let ShellEvent::TabUpdated {
                        tab_id,
                        patch,
                    } = e.event.as_ref()
                    {
                        if tab_id == id && patch.url.as_deref() == Some(new) {
                            break Some(patch.clone());
                        }
                    }
                }
                _ => break None,
            }
        });
        assert_eq!(commit.security.unwrap().level, SecurityLevel::Insecure);
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_force_close_ack_and_pump_emit_once_in_either_order() {
        let dir = tempfile::tempdir().unwrap();
        let rt = browser(dir.path());
        let owner = &rt.ownership;
        let hub = owner.shell_events().unwrap();
        let ack = |id: &str| target_destroyed(owner, 0, id);
        let pump = |id: &str| target_destroyed(owner, 0, id);
        for (id, ack_first, published) in [
            ("ack-first", true, true),
            ("pump-first", false, true),
            ("ack-without-snapshot", true, false),
            ("pump-without-snapshot", false, false),
        ] {
            if published {
                fake_target(owner, id, "https://closed.test/");
            } else {
                owner.shell_tabs.with_state(0, |state| {
                    let tab = state.tabs.entry(id.to_owned()).or_default();
                    tab.url = "https://closed.test/".into();
                    tab.title = "Cached title".into();
                });
                assert!(hub.tab(id).is_none());
            }
            mark_close(owner, id, CloseReason::User);
            let (mut cursor, _) = hub.begin(None);
            let mut history = history_events(owner);
            let prior = recent_closed(owner).len();
            if ack_first {
                ack(id);
                pump(id);
            } else {
                pump(id);
                ack(id);
            }
            assert_eq!(recent_closed(owner).len(), prior + 1);
            assert!(
                matches!(history.try_recv(), Ok(HistoryEvent::Closed { tab_id }) if tab_id == id)
            );
            assert!(matches!(
                history.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ));
            let mut closed = 0;
            while let super::super::events::Read::Event(event) = hub.next(&mut cursor) {
                if matches!(&*event.event, ShellEvent::TabClosed { tab_id, reason: CloseReason::User } if tab_id == id)
                {
                    closed += 1;
                }
            }
            assert_eq!(closed, usize::from(published));
            let entry = recent_closed(owner).into_iter().next().unwrap();
            assert_eq!(entry.url, "https://closed.test/");
            if !published {
                assert_eq!(entry.title, "Cached title");
            }
        }
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_reopen_uses_unflushed_live_url_and_title() {
        let dir = tempfile::tempdir().unwrap();
        let rt = browser(dir.path());
        let owner = &rt.ownership;
        let hub = owner.shell_events().unwrap();
        let id = "close-order";
        fake_target(owner, id, "https://old.test/");
        patch(
            owner,
            0,
            id,
            TabPatch {
                title: Some("Previously emitted title".into()),
                ..TabPatch::default()
            },
        );
        let _ = hub.begin(None);
        event(
            owner,
            0,
            id,
            None,
            &navigate_event("new", "https://new.test/"),
        );
        owner.shell_tabs.with_state(0, |state| {
            publish_title(
                owner,
                0,
                id,
                state.tabs.get_mut(id).unwrap(),
                "Unflushed title".into(),
            );
        });
        let meta = TabMeta {
            agent_access: AgentAccess::UserOnly,
            ..Default::default()
        };
        sync_meta(owner, id, &meta);
        mark_close(owner, id, CloseReason::User);
        target_destroyed(owner, 0, id);
        let entry = recent_closed(owner).into_iter().next().unwrap();
        assert_eq!(
            (entry.url.as_str(), entry.title.as_str(), entry.agent_access),
            (
                "https://new.test/",
                "Unflushed title",
                AgentAccess::UserOnly
            )
        );
        fake_target(owner, "intervening-close", &entry.url);
        owner.shell_tabs.with_state(0, |state| {
            publish_title(
                owner,
                0,
                "intervening-close",
                state.tabs.get_mut("intervening-close").unwrap(),
                entry.title.clone(),
            );
        });
        sync_meta(owner, "intervening-close", &meta);
        mark_close(owner, "intervening-close", CloseReason::User);
        target_destroyed(owner, 0, "intervening-close");
        let intervening = recent_closed(owner).into_iter().next().unwrap();
        assert_ne!(entry, intervening);
        assert!(remove_recent_closed(owner, &entry));
        assert!(!remove_recent_closed(owner, &entry));
        assert_eq!(recent_closed(owner), [intervening]);
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_explicit_open_first_event_has_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let rt = browser(dir.path());
        let owner = &rt.ownership;
        let hub = owner.shell_events().unwrap();
        let opener = rt.open_tabs()[0].get_target_id().clone();
        for (initiator, disposition, actor) in [
            (
                Initiator::User,
                Disposition::Foreground,
                CreationInitiator::User,
            ),
            (
                Initiator::Agent,
                Disposition::Foreground,
                CreationInitiator::Agent,
            ),
            (
                Initiator::User,
                Disposition::Background,
                CreationInitiator::User,
            ),
        ] {
            let (mut cursor, _) = hub.begin(None);
            let meta = TabMeta::for_open(Some("chat"), initiator, now_ms());
            let opening = begin_explicit_open(owner);
            let tab = rt.open_tab().unwrap();
            let id = tab.get_target_id();
            fake_target(owner, id, "about:blank");
            assert!(hub.tab(id).is_none());
            sync_open_meta(owner, id, &meta, Some(&opener), Some(disposition));
            sync_meta(owner, id, &meta);
            drop(opening);
            let created = until(|| loop {
                match hub.next(&mut cursor) {
                    super::super::events::Read::Event(e) => {
                        if let ShellEvent::TabCreated {
                            tab,
                            opener_tab_id,
                            disposition,
                            initiator,
                        } = e.event.as_ref()
                        {
                            if tab.tab_id == *id {
                                break Some((
                                    opener_tab_id.clone(),
                                    *disposition,
                                    *initiator,
                                    tab.owner.opened_by_chat.clone(),
                                ));
                            }
                        }
                    }
                    _ => break None,
                }
            });
            assert_eq!(
                created,
                (
                    Some(opener.clone()),
                    disposition,
                    actor,
                    Some("chat".into())
                )
            );
        }
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_favicon_clears_while_next_origin_is_loading() {
        let first = Fixture::start();
        let second = Fixture::start();
        let dir = tempfile::tempdir().unwrap();
        let rt = browser(dir.path());
        let owner = &rt.ownership;
        let hub = owner.shell_events().unwrap();
        let _subscriber = hub.listen();
        let tab = rt.open_tabs().into_iter().next().unwrap();
        let id = tab.get_target_id();
        tab.navigate_to(&format!("{}/favicon-page", first.base))
            .unwrap();
        until(|| icon(owner, id));
        assert!(hub.tab(id).unwrap().favicon_rev.is_some());
        let second_url = format!("{}/progress", second.base);
        tab.navigate_to(&second_url).unwrap();
        let current = until(|| {
            hub.tab(id)
                .filter(|state| state.url == second_url && state.loading)
        });
        assert!(
            icon(owner, id).is_none(),
            "new origin served the previous favicon"
        );
        assert_eq!(current.favicon_rev, None);
        second.release.store(true, Ordering::Relaxed);
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_client_redirect_does_not_inherit_typed_intent() {
        let fixture = Fixture::start();
        let dir = tempfile::tempdir().unwrap();
        let rt = browser(dir.path());
        let owner = &rt.ownership;
        let hub = owner.shell_events().unwrap();
        let tab = rt.open_tabs().into_iter().next().unwrap();
        let id = tab.get_target_id();
        let first = format!("{}/progress", fixture.base);
        tab.navigate_to(&first).unwrap();
        until(|| hub.tab(id).filter(|tab| tab.url == first && tab.loading));
        let mut history = history_events(owner);
        let second = format!("{}/second", fixture.base);
        mark_transition(owner, id, Transition::Typed);
        tab.evaluate("location.href='/second'", false).unwrap();
        let second_visit = until(|| match history.try_recv().ok()? {
            HistoryEvent::Commit {
                url,
                transition,
                ..
            } if url == second => Some(transition),
            _ => None,
        });
        assert_eq!(
            second_visit,
            Transition::Link,
            "pending typed intent was assigned to a different loader"
        );
        let start = format!("{}/server-redirect", fixture.base);
        let result = navigate_with_transition(owner, id, &start, Transition::Typed, |command| {
            tab.call_method(command)
        })
        .unwrap();
        assert_eq!(result.error_text, None);
        let intermediate = until(|| match history.try_recv().ok()? {
            HistoryEvent::Commit {
                url,
                transition,
                ..
            } if url.ends_with("/client-redirect") => Some(transition),
            _ => None,
        });
        assert_eq!(
            intermediate,
            Transition::Typed,
            "server redirect lost its explicit loader transition"
        );
        let final_visit = until(|| match history.try_recv().ok()? {
            HistoryEvent::Commit {
                url,
                transition,
                ..
            } if url == second => Some(transition),
            _ => None,
        });
        assert_eq!(
            final_visit,
            Transition::Link,
            "client redirect inherited the typed loader"
        );
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_progress_history_and_foreground_popup() {
        let fixture = Fixture::start();
        let dir = tempfile::tempdir().unwrap();
        let runtime = browser(dir.path());
        let tab = runtime.open_tabs().into_iter().next().unwrap();
        let id = tab.get_target_id();
        let owner = &runtime.ownership;
        let hub = owner.shell_events().unwrap();
        until(|| hub.tab(id));
        let mut history = history_events(owner);
        let url = format!("{}/progress", fixture.base);
        let reply = navigate_with_transition(owner, id, &url, Transition::Typed, |command| {
            tab.call_method(command)
        })
        .unwrap();
        assert_eq!(reply.error_text, None);
        let initial = until(|| {
            hub.tab(id)
                .filter(|state| state.url == url && state.loading)
        });
        assert!((0.1..1.0).contains(&initial.progress));
        fixture.release.store(true, Ordering::Relaxed);
        let loaded = until(|| {
            hub.tab(id)
                .filter(|state| !state.loading && state.title == "Shell progress loaded")
        });
        assert_eq!(loaded.progress, 1.0);
        assert_eq!(loaded.security.level, SecurityLevel::Neutral);
        let commit = until(|| history.try_recv().ok());
        assert!(
            matches!(commit, HistoryEvent::Commit { transition: Transition::Typed, actor: Actor::User, url: actual, .. } if actual == url)
        );
        let second = format!("{}/second", fixture.base);
        tab.navigate_to(&second).unwrap();
        let reached = until(|| {
            hub.tab(id)
                .filter(|state| state.url == second && state.can_go_back)
        });
        assert!(!reached.can_go_forward);
        tab.navigate_to(&url).unwrap();
        until(|| {
            hub.tab(id)
                .filter(|state| state.url == url && !state.loading)
        });
        let (mut cursor, _) = hub.begin(None);
        tab.wait_for_element("#popup").unwrap().click().unwrap();
        let opened = until(|| loop {
            match hub.next(&mut cursor) {
                super::super::events::Read::Event(envelope) => {
                    if let ShellEvent::TabCreated {
                        tab,
                        opener_tab_id,
                        disposition,
                        initiator,
                    } = envelope.event.as_ref()
                    {
                        if opener_tab_id.as_deref() == Some(id.as_str()) {
                            break Some((tab.tab_id.clone(), *disposition, *initiator));
                        }
                    }
                }
                _ => break None,
            }
        });
        assert_eq!(opened.1, Disposition::Foreground);
        assert_eq!(opened.2, CreationInitiator::Page);
        let popup = until(|| runtime.find_tab(&opened.0));
        until(|| hub.tab(&opened.0).filter(|state| state.url == second));
        mark_close(owner, &opened.0, CloseReason::User);
        assert!(popup.close_target().unwrap());
        let closed = until(|| take_recent_closed(owner));
        assert_eq!(closed.url, second);
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_favicon_rejects_oversize_and_requires_a_subscription() {
        let fixture = Fixture::start();
        let dir = tempfile::tempdir().unwrap();
        let runtime = browser(dir.path());
        let owner = &runtime.ownership;
        let hub = owner.shell_events().unwrap();
        let tab = runtime.open_tabs().into_iter().next().unwrap();
        let id = tab.get_target_id();
        let url = format!("{}/favicon-page", fixture.base);
        tab.navigate_to(&url).unwrap();
        until(|| {
            hub.tab(id)
                .filter(|state| state.url == url && !state.loading)
        });
        assert_eq!(fixture.icon_fetch.load(Ordering::Relaxed), 0);
        assert!(icon(owner, id).is_none());
        let _subscriber = hub.listen();
        let snapshot = until(|| hub.tab(id).filter(|state| state.favicon_rev.is_some()));
        assert_ne!(snapshot.favicon_rev, Some(0));
        let image = icon(owner, id).unwrap();
        assert_eq!(image.content_type, "image/svg+xml");
        assert_eq!(&*image.bytes, ICON.as_bytes());
        assert_eq!(fixture.icon_fetch.load(Ordering::Relaxed), 1);
    }
}
