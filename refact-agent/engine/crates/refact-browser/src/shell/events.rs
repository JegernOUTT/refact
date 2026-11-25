use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

pub const RING_CAPACITY: usize = 2048;
const PATCH_INTERVAL: Duration = Duration::from_millis(100);

macro_rules! choices {
    ($name:ident { $($variant:ident),+ $(,)? }) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name { $($variant),+ }
    };
}

choices!(Initiator {
    User,
    Agent,
    Page,
    Unknown
});
choices!(CreationInitiator {
    User,
    Agent,
    Page
});
choices!(Disposition {
    Foreground,
    Background,
    Popup
});
choices!(AgentAccess {
    Shared,
    UserOnly
});
choices!(SecurityLevel {
    Secure,
    Neutral,
    Warning,
    Insecure,
    Unknown
});
choices!(CertChecks {
    On,
    Ignored
});
choices!(SecuritySource {
    VisibleState,
    Response,
    None
});
choices!(CloseReason {
    User,
    Agent,
    Page,
    Crashed,
    Unknown
});
choices!(AgentPhase {
    Start,
    Step,
    Tab,
    End
});
choices!(DialogKind {
    Alert,
    Confirm,
    Prompt,
    Beforeunload
});
choices!(DialogClosedBy {
    User,
    Agent,
    Page,
    Navigation,
    Timeout,
    Auto
});
choices!(ChooserMode {
    Single,
    Multiple
});
choices!(ChooserClosedBy {
    User,
    Agent,
    Navigation,
    Cancel
});
choices!(AuthResolvedBy {
    User,
    Cancel,
    Timeout,
    Navigation,
    Agent
});
choices!(DownloadState {
    InProgress,
    Completed,
    Canceled,
    Interrupted
});
choices!(Actor {
    User,
    Agent
});

impl Default for Initiator {
    fn default() -> Self {
        Self::Unknown
    }
}
impl Default for AgentAccess {
    fn default() -> Self {
        Self::Shared
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Security {
    pub level: SecurityLevel,
    pub cert_checks: CertChecks,
    pub mixed_content: bool,
    pub source: SecuritySource,
}
impl Default for Security {
    fn default() -> Self {
        Self {
            level: SecurityLevel::Unknown,
            cert_checks: CertChecks::On,
            mixed_content: false,
            source: SecuritySource::None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Owner {
    pub name: Option<String>,
    pub opened_by_chat: Option<String>,
    pub last_chat: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentStep {
    pub index: usize,
    pub action: String,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentState {
    pub chat_id: String,
    pub root_chat_id: Option<String>,
    pub batch_id: String,
    pub since_ms: u64,
    pub step: Option<AgentStep>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Dialog {
    pub dialog_id: String,
    pub kind: DialogKind,
    pub message: String,
    pub default_prompt: String,
    pub frame_origin: String,
    pub during_agent: bool,
    pub opened_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Chooser {
    pub chooser_id: String,
    pub mode: ChooserMode,
    pub accept: Vec<String>,
    pub directory: bool,
    pub frame_origin: String,
    pub opened_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuthChallenge {
    pub auth_id: String,
    pub origin: String,
    pub realm: String,
    pub scheme: String,
    pub is_proxy: bool,
    pub retry: bool,
    pub insecure: bool,
    pub opened_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Download {
    pub download_id: String,
    pub tab_id: Option<String>,
    pub url: String,
    pub origin: String,
    pub filename: String,
    pub mime: Option<String>,
    pub total_bytes: Option<u64>,
    pub received_bytes: u64,
    pub state: DownloadState,
    pub actor: Actor,
    pub started_ms: u64,
    pub finished_ms: Option<u64>,
    pub error: Option<String>,
    pub available: bool,
}

macro_rules! tab_fields {
    ($($name:ident: $ty:ty = $initial:expr),+ $(,)?) => {
        #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
        pub struct TabState {
            pub tab_id: String,
            $(pub $name: $ty,)+
            pub dialog: Option<Dialog>,
            pub chooser: Option<Chooser>,
            pub auth: Option<AuthChallenge>,
        }
        impl TabState {
            pub fn new(tab_id: impl Into<String>) -> Self {
                Self { tab_id: tab_id.into(), $($name: $initial,)+ dialog: None, chooser: None, auth: None }
            }
        }
        #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
        #[serde(deny_unknown_fields)]
        pub struct TabPatch {
            $(#[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")]
              pub $name: Option<$ty>,)+
        }
        impl TabPatch {
            fn apply(&self, tab: &mut TabState) {
                $(if let Some(value) = &self.$name { tab.$name = value.clone(); })+
            }
            fn merge(&mut self, newer: Self) {
                $(if newer.$name.is_some() { self.$name = newer.$name; })+
            }
            fn is_empty(&self) -> bool { $(self.$name.is_none())&&+ }
        }
    };
}

fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

tab_fields! {
    url: String = String::new(),
    title: String = String::new(),
    favicon_rev: Option<u64> = None,
    loading: bool = false,
    progress: f64 = 1.0,
    can_go_back: bool = false,
    can_go_forward: bool = false,
    security: Security = Security::default(),
    crashed: bool = false,
    opener_tab_id: Option<String> = None,
    initiator: Initiator = Initiator::Unknown,
    owner: Owner = Owner::default(),
    agent_access: AgentAccess = AgentAccess::Shared,
    zoom: f64 = 1.0,
    agent: Option<AgentState> = None,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ShellEvent {
    Snapshot {
        tabs: Vec<TabState>,
        downloads: Vec<Download>,
    },
    TabCreated {
        tab: TabState,
        opener_tab_id: Option<String>,
        disposition: Disposition,
        initiator: CreationInitiator,
    },
    TabUpdated {
        tab_id: String,
        patch: TabPatch,
    },
    TabClosed {
        tab_id: String,
        reason: CloseReason,
    },
    AgentActivity {
        tab_id: String,
        chat_id: String,
        root_chat_id: Option<String>,
        batch_id: String,
        phase: AgentPhase,
        #[serde(skip_serializing_if = "Option::is_none")]
        step: Option<AgentStep>,
        #[serde(skip_serializing_if = "Option::is_none")]
        ok: Option<bool>,
    },
    DialogOpened {
        tab_id: String,
        dialog: Dialog,
    },
    DialogClosed {
        tab_id: String,
        dialog_id: String,
        by: DialogClosedBy,
    },
    FileChooserOpened {
        tab_id: String,
        chooser: Chooser,
    },
    FileChooserClosed {
        tab_id: String,
        chooser_id: String,
        by: ChooserClosedBy,
    },
    AuthRequired {
        tab_id: String,
        auth: AuthChallenge,
    },
    AuthResolved {
        tab_id: String,
        auth_id: String,
        by: AuthResolvedBy,
    },
    DownloadUpdated {
        download: Download,
    },
    DownloadRemoved {
        download_id: String,
    },
    FindUpdated {
        tab_id: String,
        find_seq: u64,
        matches: usize,
        active: usize,
        capped: bool,
    },
    RuntimeChanged {
        new_runtime_id: Option<String>,
    },
    Resync {},
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resume {
    pub runtime_id: String,
    pub epoch: u64,
    pub seq: u64,
}

#[derive(Debug, Serialize)]
pub struct Envelope {
    pub v: u8,
    pub runtime_id: Option<Arc<str>>,
    pub epoch: u64,
    pub seq: u64,
    #[serde(flatten)]
    pub event: Arc<ShellEvent>,
}

impl Envelope {
    pub fn new(runtime_id: Option<Arc<str>>, epoch: u64, seq: u64, event: Arc<ShellEvent>) -> Self {
        Self {
            v: 1,
            runtime_id,
            epoch,
            seq,
            event,
        }
    }

    pub fn sse(&self) -> Result<String, serde_json::Error> {
        Ok(format!(
            "id: {}\ndata: {}\n\n",
            self.seq,
            serde_json::to_string(self)?
        ))
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Cursor {
    epoch: u64,
    seq: u64,
}

pub enum Read {
    Event(Envelope),
    Waiting,
    RuntimeChanged,
    Resync(Envelope),
}

#[derive(Default)]
struct TabRate {
    last: Option<Instant>,
    last_seq: u64,
    pending: Option<TabPatch>,
}

struct State {
    epoch: u64,
    retired: bool,
    seq: u64,
    exposed: u64,
    ring: VecDeque<(u64, Arc<ShellEvent>)>,
    tabs: HashMap<String, TabState>,
    adopted: HashSet<String>,
    closing: HashSet<String>,
    adoption_requests: HashSet<String>,
    downloads: HashMap<String, Download>,
    rates: HashMap<String, TabRate>,
    pending_count: usize,
}

pub struct ShellEvents {
    runtime_id: Arc<str>,
    state: Mutex<State>,
    changed: Notify,
    listeners: std::sync::atomic::AtomicUsize,
}

pub struct Listener(Arc<ShellEvents>);
impl Drop for Listener {
    fn drop(&mut self) {
        self.0
            .listeners
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

impl ShellEvents {
    pub fn new(runtime_id: &str, epoch: u64) -> Self {
        Self {
            runtime_id: Arc::from(runtime_id),
            state: Mutex::new(State {
                epoch,
                retired: false,
                seq: 0,
                exposed: 0,
                ring: VecDeque::with_capacity(RING_CAPACITY),
                tabs: HashMap::new(),
                adopted: HashSet::new(),
                closing: HashSet::new(),
                adoption_requests: HashSet::new(),
                downloads: HashMap::new(),
                rates: HashMap::new(),
                pending_count: 0,
            }),
            changed: Notify::new(),
            listeners: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn changed(&self) -> &Notify {
        &self.changed
    }
    pub fn subscriber_count(&self) -> usize {
        self.listeners.load(std::sync::atomic::Ordering::Relaxed)
    }
    pub fn listen(self: &Arc<Self>) -> Listener {
        self.listeners
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Listener(self.clone())
    }
    pub fn needs_adoption(&self, tab_id: &str) -> bool {
        let state = self.state();
        !state.retired && !state.adopted.contains(tab_id) && !state.closing.contains(tab_id)
    }

    pub fn adoption_candidates(&self) -> std::collections::BTreeSet<String> {
        let state = self.state();
        if state.retired {
            return Default::default();
        }
        state
            .tabs
            .keys()
            .chain(&state.adoption_requests)
            .filter(|id| !state.adopted.contains(*id) && !state.closing.contains(*id))
            .cloned()
            .collect()
    }

    pub fn request_adoption(&self, ids: impl IntoIterator<Item = String>) {
        let mut state = self.state();
        if state.retired {
            return;
        }
        for id in ids {
            if !state.adopted.contains(&id) && !state.closing.contains(&id) {
                state.adoption_requests.insert(id);
            }
        }
    }

    pub(crate) fn mark_adopted(&self, tab_id: &str) {
        let mut state = self.state();
        state.adoption_requests.remove(tab_id);
        state.adopted.insert(tab_id.to_owned());
    }

    pub(crate) fn forget_adopted(&self, tab_id: &str) {
        let mut state = self.state();
        state.adopted.remove(tab_id);
        state.adoption_requests.remove(tab_id);
    }

    pub(crate) fn mark_closing(&self, tab_id: &str) {
        self.state().closing.insert(tab_id.to_owned());
    }

    pub(crate) fn clear_closing(&self, tab_id: &str) {
        self.state().closing.remove(tab_id);
    }

    pub(crate) fn target_gone(&self, tab_id: &str) {
        let mut state = self.state();
        state.closing.remove(tab_id);
        state.adopted.remove(tab_id);
        state.adoption_requests.remove(tab_id);
    }

    pub(crate) fn has_pending_patches(&self) -> bool {
        self.state().pending_count != 0
    }

    pub fn tab(&self, tab_id: &str) -> Option<TabState> {
        self.state().tabs.get(tab_id).cloned()
    }
    pub fn retire(&self) {
        self.state().retired = true;
        self.changed.notify_waiters();
    }
    pub fn reset_epoch(&self, epoch: u64) {
        let mut s = self.state();
        if epoch <= s.epoch || s.retired {
            return;
        }
        s.epoch = epoch;
        s.seq = 0;
        s.exposed = 0;
        s.ring.clear();
        s.rates.clear();
        s.pending_count = 0;
        s.tabs.clear();
        s.closing.clear();
        s.adoption_requests.clear();
        drop(s);
        self.changed.notify_waiters();
    }

    pub fn publish(&self, event: ShellEvent) {
        self.publish_at(None, event, Instant::now());
    }

    pub fn publish_in_epoch(&self, epoch: u64, event: ShellEvent) {
        self.publish_at(Some(epoch), event, Instant::now());
    }

    fn publish_at(&self, epoch: Option<u64>, mut event: ShellEvent, now: Instant) {
        sanitize(&mut event);
        let mut s = self.state();
        if s.retired || epoch.is_some_and(|epoch| epoch != s.epoch) {
            return;
        }
        let emitted = match event {
            ShellEvent::TabUpdated {
                tab_id,
                patch,
            } => s.patch(tab_id, patch, now),
            ShellEvent::TabCreated {
                ref tab, ..
            } if s.tabs.contains_key(&tab.tab_id) => false,
            ShellEvent::TabClosed {
                ref tab_id, ..
            } if !s.tabs.contains_key(tab_id) => false,
            ShellEvent::Snapshot {
                ..
            }
            | ShellEvent::Resync {
                ..
            }
            | ShellEvent::RuntimeChanged {
                ..
            } => false,
            _ => {
                s.update(&event);
                s.push(event);
                true
            }
        };
        drop(s);
        if emitted {
            self.changed.notify_waiters();
        }
    }

    pub fn flush_due(&self) {
        self.flush_at(Instant::now());
    }

    fn flush_at(&self, now: Instant) {
        let mut s = self.state();
        if s.retired {
            return;
        }
        if s.pending_count == 0 {
            return;
        }
        let mut ready = Vec::new();
        for (id, rate) in &mut s.rates {
            if rate.last.is_some_and(|last| now >= last + PATCH_INTERVAL) {
                if let Some(patch) = rate.pending.take() {
                    rate.last = Some(now);
                    ready.push((id.clone(), patch));
                }
            }
        }
        s.pending_count -= ready.len();
        let emitted = !ready.is_empty();
        let listed = ready
            .iter()
            .any(|(_, patch)| patch.title.is_some() || patch.url.is_some());
        for (tab_id, patch) in ready {
            s.push_patch(tab_id, patch);
        }
        drop(s);
        if emitted {
            self.changed.notify_waiters();
        }
        if listed {
            crate::changes::notify(crate::changes::BrowserChange::Titles);
        }
    }

    pub fn begin(&self, resume: Option<&Resume>) -> (Cursor, Option<Envelope>) {
        let mut s = self.state();
        if let Some(resume) = resume {
            if resume.runtime_id.as_str() == &*self.runtime_id
                && resume.epoch == s.epoch
                && resume.seq <= s.seq
                && (resume.seq == s.seq
                    || s.contains(resume.seq)
                    || (resume.seq == 0 && s.contains(1)))
            {
                s.exposed = s.exposed.max(resume.seq);
                return (
                    Cursor {
                        epoch: s.epoch,
                        seq: resume.seq,
                    },
                    None,
                );
            }
        }
        s.exposed = s.seq;
        let mut tabs: Vec<_> = s.tabs.values().cloned().collect();
        tabs.sort_unstable_by(|a, b| a.tab_id.cmp(&b.tab_id));
        let mut downloads: Vec<_> = s.downloads.values().cloned().collect();
        downloads.sort_unstable_by(|a, b| a.download_id.cmp(&b.download_id));
        (
            Cursor {
                epoch: s.epoch,
                seq: s.seq,
            },
            Some(self.envelope(
                s.epoch,
                s.seq,
                Arc::new(ShellEvent::Snapshot {
                    tabs,
                    downloads,
                }),
            )),
        )
    }

    pub fn next(&self, cursor: &mut Cursor) -> Read {
        let mut s = self.state();
        if s.retired || cursor.epoch != s.epoch {
            return Read::RuntimeChanged;
        }
        if cursor.seq == s.seq {
            return Read::Waiting;
        }
        let seq = cursor.seq + 1;
        let event = s
            .ring
            .front()
            .and_then(|(first, _)| seq.checked_sub(*first))
            .and_then(|i| s.ring.get(i as usize))
            .map(|(_, event)| event.clone());
        let Some(event) = event else {
            return Read::Resync(self.envelope(cursor.epoch, seq, Arc::new(ShellEvent::Resync {})));
        };
        cursor.seq = seq;
        s.exposed = s.exposed.max(seq);
        Read::Event(self.envelope(cursor.epoch, seq, event))
    }

    pub fn runtime_changed(&self, cursor: Cursor, new_runtime_id: Option<String>) -> Envelope {
        self.envelope(
            cursor.epoch,
            cursor.seq + 1,
            Arc::new(ShellEvent::RuntimeChanged {
                new_runtime_id,
            }),
        )
    }

    fn envelope(&self, epoch: u64, seq: u64, event: Arc<ShellEvent>) -> Envelope {
        Envelope::new(Some(self.runtime_id.clone()), epoch, seq, event)
    }
}

impl State {
    fn contains(&self, seq: u64) -> bool {
        self.ring
            .front()
            .is_some_and(|(first, _)| *first <= seq && seq <= self.seq)
    }

    fn push(&mut self, event: ShellEvent) {
        self.seq += 1;
        if self.ring.len() == RING_CAPACITY {
            self.ring.pop_front();
        }
        self.ring.push_back((self.seq, Arc::new(event)));
    }

    fn push_patch(&mut self, tab_id: String, patch: TabPatch) {
        patch.apply(self.tabs.get_mut(&tab_id).unwrap());
        self.rates.get_mut(&tab_id).unwrap().last_seq = self.seq + 1;
        self.push(ShellEvent::TabUpdated {
            tab_id,
            patch,
        });
    }

    fn patch(&mut self, tab_id: String, patch: TabPatch, now: Instant) -> bool {
        if patch.is_empty() || !self.tabs.contains_key(&tab_id) {
            return false;
        }
        let rate = self.rates.entry(tab_id.clone()).or_default();
        if rate.last.is_some_and(|last| now < last + PATCH_INTERVAL) {
            if rate.pending.is_none() {
                if rate.last_seq > self.exposed {
                    let index = self
                        .ring
                        .front()
                        .and_then(|(first, _)| rate.last_seq.checked_sub(*first));
                    if let Some((_, event)) = index.and_then(|i| self.ring.get_mut(i as usize)) {
                        if let ShellEvent::TabUpdated {
                            patch: unread, ..
                        } = Arc::make_mut(event)
                        {
                            patch.apply(self.tabs.get_mut(&tab_id).unwrap());
                            unread.merge(patch);
                            return false;
                        }
                    }
                }
                self.pending_count += 1;
            }
            rate.pending
                .get_or_insert_with(TabPatch::default)
                .merge(patch);
            return false;
        }
        let patch = if let Some(mut pending) = rate.pending.take() {
            self.pending_count -= 1;
            pending.merge(patch);
            pending
        } else {
            patch
        };
        rate.last = Some(now);
        self.push_patch(tab_id, patch);
        true
    }

    fn update(&mut self, event: &ShellEvent) {
        match event {
            ShellEvent::TabCreated {
                tab, ..
            } => {
                self.tabs.insert(tab.tab_id.clone(), tab.clone());
            }
            ShellEvent::TabClosed {
                tab_id, ..
            } => {
                self.tabs.remove(tab_id);
                self.adopted.remove(tab_id);
                if self
                    .rates
                    .remove(tab_id)
                    .is_some_and(|rate| rate.pending.is_some())
                {
                    self.pending_count -= 1;
                }
            }
            ShellEvent::DownloadUpdated {
                download,
            } => {
                self.downloads
                    .insert(download.download_id.clone(), download.clone());
            }
            ShellEvent::DownloadRemoved {
                download_id,
            } => {
                self.downloads.remove(download_id);
            }
            ShellEvent::DialogOpened {
                tab_id,
                dialog,
            } => {
                if let Some(tab) = self.tabs.get_mut(tab_id) {
                    tab.dialog = Some(dialog.clone());
                }
            }
            ShellEvent::DialogClosed {
                tab_id,
                dialog_id,
                ..
            } => {
                if let Some(tab) = self.tabs.get_mut(tab_id) {
                    if tab
                        .dialog
                        .as_ref()
                        .is_some_and(|d| &d.dialog_id == dialog_id)
                    {
                        tab.dialog = None;
                    }
                }
            }
            ShellEvent::FileChooserOpened {
                tab_id,
                chooser,
            } => {
                if let Some(tab) = self.tabs.get_mut(tab_id) {
                    tab.chooser = Some(chooser.clone());
                }
            }
            ShellEvent::FileChooserClosed {
                tab_id,
                chooser_id,
                ..
            } => {
                if let Some(tab) = self.tabs.get_mut(tab_id) {
                    if tab
                        .chooser
                        .as_ref()
                        .is_some_and(|c| &c.chooser_id == chooser_id)
                    {
                        tab.chooser = None;
                    }
                }
            }
            ShellEvent::AuthRequired {
                tab_id,
                auth,
            } => {
                if let Some(tab) = self.tabs.get_mut(tab_id) {
                    tab.auth = Some(auth.clone());
                }
            }
            ShellEvent::AuthResolved {
                tab_id,
                auth_id,
                ..
            } => {
                if let Some(tab) = self.tabs.get_mut(tab_id) {
                    if tab.auth.as_ref().is_some_and(|a| &a.auth_id == auth_id) {
                        tab.auth = None;
                    }
                }
            }
            _ => {}
        }
    }
}

fn cap(s: &mut String, chars: usize) {
    if let Some((end, _)) = s.char_indices().nth(chars) {
        s.truncate(end);
    }
}

fn sanitize(event: &mut ShellEvent) {
    match event {
        ShellEvent::TabCreated {
            tab, ..
        } => {
            cap(&mut tab.title, 1024);
            cap(&mut tab.url, 8192);
        }
        ShellEvent::TabUpdated {
            patch, ..
        } => {
            if let Some(title) = &mut patch.title {
                cap(title, 1024);
            }
            if let Some(url) = &mut patch.url {
                cap(url, 8192);
            }
            if let Some(Some(agent)) = &mut patch.agent {
                if let Some(step) = &mut agent.step {
                    cap(&mut step.summary, 200);
                }
            }
        }
        ShellEvent::AgentActivity {
            step: Some(step), ..
        } => cap(&mut step.summary, 200),
        ShellEvent::DialogOpened {
            dialog, ..
        } => {
            cap(&mut dialog.message, 4096);
            cap(&mut dialog.default_prompt, 8192);
            cap(&mut dialog.frame_origin, 8192);
        }
        ShellEvent::FileChooserOpened {
            chooser, ..
        } => {
            chooser.accept.truncate(256);
            for value in &mut chooser.accept {
                cap(value, 255);
            }
            cap(&mut chooser.frame_origin, 8192);
        }
        ShellEvent::AuthRequired {
            auth, ..
        } => {
            cap(&mut auth.realm, 256);
            cap(&mut auth.origin, 8192);
            cap(&mut auth.scheme, 32);
        }
        ShellEvent::DownloadUpdated {
            download,
        } => {
            cap(&mut download.filename, 255);
            cap(&mut download.url, 8192);
            cap(&mut download.origin, 8192);
        }
        _ => {}
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |age| age.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn create(hub: &ShellEvents, id: &str) {
        hub.publish(ShellEvent::TabCreated {
            tab: TabState::new(id),
            opener_tab_id: None,
            disposition: Disposition::Foreground,
            initiator: CreationInitiator::User,
        });
    }

    fn read(hub: &ShellEvents, cursor: &mut Cursor) -> Envelope {
        match hub.next(cursor) {
            Read::Event(event) => event,
            _ => panic!("expected sequenced event"),
        }
    }

    #[test]
    fn snapshots_and_replays_use_the_same_ordered_resume_cursor() {
        let hub = ShellEvents::new("r1", 4);
        create(&hub, "first");
        let (mut live, snapshot) = hub.begin(None);
        let snapshot = snapshot.unwrap();
        assert_eq!(snapshot.seq, 1);
        assert!(
            matches!(&*snapshot.event, ShellEvent::Snapshot { tabs, downloads } if tabs.iter().map(|t| t.tab_id.as_str()).collect::<Vec<_>>() == ["first"] && downloads.is_empty())
        );
        create(&hub, "second");
        let resume = Resume {
            runtime_id: "r1".to_owned(),
            epoch: 4,
            seq: 1,
        };
        let (mut replay, second_snapshot) = hub.begin(Some(&resume));
        assert!(second_snapshot.is_none());
        let a = read(&hub, &mut live);
        let b = read(&hub, &mut replay);
        assert_eq!(a.sse().unwrap(), b.sse().unwrap());
        assert!(matches!(&*b.event, ShellEvent::TabCreated { tab, .. } if tab.tab_id == "second"));
        assert_eq!(b.seq, 2);
        assert!(matches!(hub.next(&mut replay), Read::Waiting));
    }

    #[test]
    fn closing_and_adopted_tabs_do_not_keep_adoption_pending() {
        let hub = ShellEvents::new("r1", 0);
        hub.mark_closing("startup");
        create(&hub, "startup");
        hub.request_adoption(["status_only".to_owned()]);
        assert_eq!(hub.adoption_candidates(), ["status_only".to_owned()].into());
        hub.mark_adopted("status_only");
        assert!(hub.adoption_candidates().is_empty());
        hub.target_gone("startup");
        hub.publish(ShellEvent::TabClosed {
            tab_id: "startup".to_owned(),
            reason: CloseReason::Unknown,
        });
        assert!(hub.adoption_candidates().is_empty());
    }

    #[test]
    fn an_overrun_emits_resync_and_expired_resume_gets_a_snapshot() {
        let hub = ShellEvents::new("r1", 4);
        create(&hub, "t1");
        let (mut reader, _) = hub.begin(None);
        for seq in 1..=(RING_CAPACITY + 1) as u64 {
            hub.publish(ShellEvent::FindUpdated {
                tab_id: "t1".to_owned(),
                find_seq: seq,
                matches: 1,
                active: 1,
                capped: false,
            });
        }
        let Read::Resync(resync) = hub.next(&mut reader) else {
            panic!("overrun must not silently skip")
        };
        assert_eq!(
            serde_json::to_value(resync).unwrap(),
            json!({"v":1,"runtime_id":"r1","epoch":4,"seq":2,"type":"resync"})
        );
        let (_, snapshot) = hub.begin(Some(&Resume {
            runtime_id: "r1".into(),
            epoch: 4,
            seq: 1,
        }));
        assert_eq!(snapshot.unwrap().seq, RING_CAPACITY as u64 + 2);
    }

    #[test]
    fn patches_merge_across_other_tabs_until_observed_then_wait_for_rate_slot() {
        let hub = ShellEvents::new("r1", 0);
        create(&hub, "a");
        create(&hub, "b");
        let (mut live, _) = hub.begin(None);
        let now = Instant::now();
        let patch = |tab: &str, patch, ms| {
            hub.publish_at(
                None,
                ShellEvent::TabUpdated {
                    tab_id: tab.into(),
                    patch,
                },
                now + Duration::from_millis(ms),
            )
        };
        patch(
            "a",
            TabPatch {
                title: Some("initial".into()),
                ..Default::default()
            },
            0,
        );
        patch(
            "b",
            TabPatch {
                crashed: Some(true),
                ..Default::default()
            },
            1,
        );
        patch(
            "a",
            TabPatch {
                url: Some("about:blank".into()),
                ..Default::default()
            },
            2,
        );
        let first = read(&hub, &mut live);
        assert!(
            matches!(&*first.event, ShellEvent::TabUpdated { tab_id, patch } if tab_id == "a" && patch.url.as_deref() == Some("about:blank") && patch.title.as_deref() == Some("initial"))
        );
        patch(
            "a",
            TabPatch {
                title: Some("latest".into()),
                ..Default::default()
            },
            3,
        );
        let second = read(&hub, &mut live);
        assert!(matches!(&*second.event, ShellEvent::TabUpdated { tab_id, .. } if tab_id == "b"));
        hub.flush_at(now + Duration::from_millis(99));
        assert!(matches!(hub.next(&mut live), Read::Waiting));
        assert_eq!(hub.tab("a").unwrap().title, "initial");
        hub.flush_at(now + Duration::from_millis(100));
        assert!(
            matches!(&*read(&hub, &mut live).event, ShellEvent::TabUpdated { tab_id, patch } if tab_id == "a" && patch.title.as_deref() == Some("latest"))
        );
        assert_eq!(hub.tab("a").unwrap().title, "latest");
    }

    #[test]
    fn prompts_have_id_fences_and_patch_null_differs_from_absence() {
        let hub = ShellEvents::new("r1", 0);
        create(&hub, "t1");
        let dialog = Dialog {
            dialog_id: "d2".into(),
            kind: DialogKind::Beforeunload,
            message: "é".repeat(4100),
            default_prompt: String::new(),
            frame_origin: "https://example.com".into(),
            during_agent: false,
            opened_ms: 1,
        };
        hub.publish(ShellEvent::DialogOpened {
            tab_id: "t1".into(),
            dialog,
        });
        hub.publish(ShellEvent::DialogClosed {
            tab_id: "t1".into(),
            dialog_id: "d1".into(),
            by: DialogClosedBy::Timeout,
        });
        let dialog = hub.tab("t1").unwrap().dialog.unwrap();
        assert_eq!(dialog.dialog_id, "d2");
        assert_eq!(dialog.message.chars().count(), 4096);
        assert_eq!(serde_json::to_value(dialog.kind).unwrap(), "beforeunload");
        hub.publish(ShellEvent::DialogClosed {
            tab_id: "t1".into(),
            dialog_id: "d2".into(),
            by: DialogClosedBy::User,
        });
        assert_eq!(hub.tab("t1").unwrap().dialog, None);
        let patch: TabPatch = serde_json::from_value(json!({"favicon_rev": null})).unwrap();
        assert_eq!(patch.favicon_rev, Some(None));
        assert_eq!(patch.agent, None);
        assert_eq!(
            serde_json::to_value(patch).unwrap(),
            json!({"favicon_rev": null})
        );
        assert!(serde_json::from_value::<TabPatch>(json!({"dialog":null})).is_err());
    }

    #[test]
    fn reconnect_fences_old_producers_and_consumers() {
        let hub = Arc::new(ShellEvents::new("r1", 0));
        let mut reader = hub.begin(None).0;
        create(&hub, "old");
        let listener = hub.listen();
        assert_eq!(hub.subscriber_count(), 1);
        hub.reset_epoch(1);
        hub.publish_in_epoch(
            0,
            ShellEvent::FindUpdated {
                tab_id: "old".into(),
                find_seq: 1,
                matches: 1,
                active: 1,
                capped: false,
            },
        );
        assert!(matches!(hub.next(&mut reader), Read::RuntimeChanged));
        let (mut reader, snapshot) = hub.begin(None);
        assert_eq!(snapshot.unwrap().seq, 0);
        assert!(matches!(hub.next(&mut reader), Read::Waiting));
        hub.retire();
        assert!(matches!(hub.next(&mut reader), Read::RuntimeChanged));
        drop(listener);
        assert_eq!(hub.subscriber_count(), 0);
    }
}
