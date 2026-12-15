use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

#[cfg(any(test, feature = "test-support"))]
use axum::response::sse::Event;
#[cfg(any(test, feature = "test-support"))]
use futures::Stream;
use parking_lot::Mutex;
use refact_codegraph::CodeGraphService;
use serde::Serialize;
use serde_json::value::RawValue;
use refact_runtime_api::event_bus::payload::{ClientStatePayload, ClientStateSection};
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::{watch, Notify, Semaphore};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::projection::{CapsMetadata, IndexingMetadata, IndexingState, ModesMetadata};

const MAX_SECTION_BYTES: usize = 512 * 1024;
const REPLAY_COUNT: usize = 64;
const REPLAY_BYTES: usize = 4 * 1024 * 1024;
const MAX_SUBSCRIBERS: usize = 64;

type Payload = Arc<RawValue>;

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Section {
    Caps,
    Modes,
    Indexing,
}

pub enum SectionUpdate {
    Caps(CapsMetadata),
    Modes(ModesMetadata),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    epoch: Uuid,
    seq: u64,
}

impl Cursor {
    /// Parses a `Last-Event-ID` cursor of the SSE subscription (used only by tests now).
    #[cfg(any(test, feature = "test-support"))]
    pub fn parse(value: &str) -> Option<Self> {
        let (epoch, seq) = value.split_once(':')?;
        if epoch.len() != 36
            || seq.is_empty()
            || seq.len() > 20
            || !seq.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        Some(Self {
            epoch: Uuid::parse_str(epoch).ok()?,
            seq: seq.parse().ok()?,
        })
    }
}

impl fmt::Display for Cursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.epoch, self.seq)
    }
}

#[derive(Clone, Default, Serialize)]
struct Sections {
    caps: Option<Payload>,
    modes: Option<Payload>,
    indexing: Option<Payload>,
}

impl Sections {
    fn get_mut(&mut self, section: Section) -> &mut Option<Payload> {
        match section {
            Section::Caps => &mut self.caps,
            Section::Modes => &mut self.modes,
            Section::Indexing => &mut self.indexing,
        }
    }
}

#[derive(Clone, Serialize)]
struct Change {
    schema_version: u8,
    section: Section,
    value: Option<Payload>,
}

impl Change {
    fn bytes(&self) -> usize {
        self.value.as_ref().map_or(0, |value| value.get().len())
    }
}

#[cfg(any(test, feature = "test-support"))]
enum Frame {
    Snapshot(Cursor, Sections),
    Change(Cursor, Change),
}

#[cfg(any(test, feature = "test-support"))]
impl Frame {
    fn cursor(&self) -> Cursor {
        match self {
            Self::Snapshot(cursor, _) | Self::Change(cursor, _) => *cursor,
        }
    }

    fn into_event(self) -> Result<Event, axum::Error> {
        #[derive(Serialize)]
        struct Snapshot {
            schema_version: u8,
            sections: Sections,
        }

        let event = Event::default().id(self.cursor().to_string());
        let event = match self {
            Self::Snapshot(_, sections) => event.event("snapshot").json_data(Snapshot {
                schema_version: 1,
                sections,
            }),
            Self::Change(_, change) => event.event("change").json_data(change),
        };
        event.map_err(axum::Error::new)
    }
}

struct State {
    cursor: Cursor,
    sections: Sections,
    workspace_generation: u64,
    indexing_seed: Option<(IndexingState, usize)>,
    indexing_origin: Option<u64>,
    indexing_graph: Option<IndexingMetadata>,
    indexing_files: Option<crate::file_index::FileIndexStatus>,
    replay: VecDeque<Change>,
    replay_bytes: usize,
}

#[cfg(any(test, feature = "test-support"))]
impl State {
    fn next(&self, resume: Option<Cursor>) -> Option<Frame> {
        if let Some(resume) = resume.filter(|resume| resume.epoch == self.cursor.epoch) {
            match self.cursor.seq.checked_sub(resume.seq) {
                Some(0) => return None,
                Some(distance) if distance <= self.replay.len() as u64 => {
                    return Some(Frame::Change(
                        Cursor {
                            seq: resume.seq + 1,
                            ..self.cursor
                        },
                        self.replay[self.replay.len() - distance as usize].clone(),
                    ));
                }
                _ => {}
            }
        }
        Some(Frame::Snapshot(self.cursor, self.sections.clone()))
    }
}

pub struct ClientStateHub {
    state: Mutex<State>,
    /// `State::workspace_generation`, stored inside the same critical section so hot paths can
    /// read it without the hub lock.
    published_workspace: AtomicU64,
    changed: watch::Sender<Cursor>,
    workspace_changed: watch::Sender<u64>,
    indexing_refresh: Notify,
    subscribers: Arc<Semaphore>,
    closed: CancellationToken,
}

impl ClientStateHub {
    pub(crate) fn new() -> Self {
        let cursor = Cursor {
            epoch: Uuid::new_v4(),
            seq: 0,
        };
        let (changed, _) = watch::channel(cursor);
        Self {
            state: Mutex::new(State {
                cursor,
                sections: Sections::default(),
                workspace_generation: 0,
                indexing_seed: None,
                indexing_origin: None,
                indexing_graph: None,
                indexing_files: None,
                replay: VecDeque::with_capacity(REPLAY_COUNT),
                replay_bytes: 0,
            }),
            published_workspace: AtomicU64::new(0),
            changed,
            workspace_changed: watch::channel(0).0,
            indexing_refresh: Notify::new(),
            subscribers: Arc::new(Semaphore::new(MAX_SUBSCRIBERS)),
            closed: CancellationToken::new(),
        }
    }

    pub fn cancellation(&self) -> CancellationToken {
        self.closed.clone()
    }

    pub async fn project_onto_event_bus(
        &self,
        bus: &crate::event_bus_core::hub::Hub,
        keys: [refact_runtime_api::event_bus::TopicKey; 3],
    ) {
        use crate::event_bus_core::hub::Partition;
        use refact_runtime_api::event_bus::GapReason;

        let mut changed = self.changed.subscribe();
        let mut epoch = None;
        let mut previous: [Option<Payload>; 3] = Default::default();
        loop {
            let _ = changed.borrow_and_update();
            {
                let state = self.state.lock();
                let current_epoch = state.cursor.epoch;
                let sections = state.sections.clone();
                let reset = epoch != Some(current_epoch);
                let values = [sections.caps, sections.modes, sections.indexing];
                for (index, (section, value)) in [
                    ClientStateSection::Caps,
                    ClientStateSection::Modes,
                    ClientStateSection::Indexing,
                ]
                .into_iter()
                .zip(&values)
                .enumerate()
                {
                    if !reset
                        && previous[index].as_deref().map(RawValue::get)
                            == value.as_deref().map(RawValue::get)
                    {
                        continue;
                    }
                    let key = keys[index].clone();
                    let snapshot = ClientStatePayload::Snapshot {
                        schema_version: 1,
                        sections: [(section, value.clone())].into(),
                    };
                    let result = if reset {
                        bus.reset(Partition::Project, key.clone(), &snapshot)
                    } else {
                        let delta = ClientStatePayload::Change {
                            schema_version: 1,
                            section,
                            value: value.clone(),
                        };
                        bus.publish(Partition::Project, key.clone(), &snapshot, Some(&delta))
                    };
                    if result.is_err() {
                        bus.invalidate(Partition::Project, key, GapReason::SourceLag);
                    }
                }
                epoch = Some(current_epoch);
                previous = values;
            }
            tokio::select! {
                _ = self.closed.cancelled() => return,
                changed = changed.changed() => if changed.is_err() { return; },
            }
        }
    }

    pub fn close(&self) {
        self.subscribers.close();
        self.closed.cancel();
    }

    pub fn publish(&self, update: SectionUpdate) {
        let (section, payload) = match update {
            SectionUpdate::Caps(value) => (Section::Caps, serde_json::value::to_raw_value(&value)),
            SectionUpdate::Modes(value) => {
                (Section::Modes, serde_json::value::to_raw_value(&value))
            }
        };
        match payload {
            Ok(value) if value.get().len() <= MAX_SECTION_BYTES => {
                self.replace(section, Some(Arc::from(value)));
            }
            _ => {
                tracing::warn!(
                    ?section,
                    "client-state projection exceeded its transport budget or failed serialization"
                );
                match section {
                    Section::Caps => self.publish_caps_unavailable_if_absent(),
                    _ => self.invalidate(section),
                }
            }
        }
    }

    pub fn publish_caps_unavailable_if_absent(&self) {
        let mut state = self.state.lock();
        if state.sections.caps.is_none() {
            let value = RawValue::from_string(r#"{"status":"unavailable","last_error":"Model capabilities could not be loaded."}"#.to_owned())
                .expect("valid constant caps status");
            self.replace_locked(&mut state, Section::Caps, Some(Arc::from(value)));
        }
    }

    pub fn invalidate(&self, section: Section) {
        self.replace(section, None);
    }

    pub fn workspace_generation(&self) -> u64 {
        self.state.lock().workspace_generation
    }

    /// The generation the last workspace change published; never waits on the hub lock.
    pub(crate) fn published_workspace_generation(&self) -> u64 {
        self.published_workspace.load(Ordering::SeqCst)
    }

    /// Holds the hub's state lock, as a long publication would.
    #[cfg(test)]
    pub(crate) fn hold_state_for_test(&self) -> impl Sized + '_ {
        self.state.lock()
    }

    pub(crate) fn indexing_origin(&self) -> Option<u64> {
        self.state.lock().indexing_origin
    }

    pub fn request_indexing_refresh(&self) -> bool {
        if self.closed.is_cancelled() {
            return false;
        }
        self.indexing_refresh.notify_one();
        true
    }

    pub async fn wait_for_indexing_refresh(&self) {
        self.indexing_refresh.notified().await;
    }

    pub fn watch_indexing_workspace(&self) -> watch::Receiver<u64> {
        self.workspace_changed.subscribe()
    }

    pub(crate) async fn wait_for_indexing_workspace_change(&self, generation: u64) {
        let mut changed = self.watch_indexing_workspace();
        let _ = changed.wait_for(|current| *current != generation).await;
    }

    pub(crate) async fn wait_for_indexing_ready(
        &self,
        service: &AsyncMutex<Option<Arc<CodeGraphService>>>,
        shutdown: &AtomicBool,
    ) -> Result<(), &'static str> {
        const SHUTDOWN: &str = "engine is shutting down";
        let mut changed = self.changed.subscribe();
        loop {
            if self.closed.is_cancelled() || shutdown.load(Ordering::Acquire) {
                return Err(SHUTDOWN);
            }
            let _ = *changed.borrow_and_update();
            let phase = self.state.lock().indexing_seed;
            match phase {
                None | Some((IndexingState::TurnedOff, _)) => {
                    return Err("CodeGraph is not running")
                }
                Some((IndexingState::Error, _)) => return Err("CodeGraph indexing failed"),
                Some((IndexingState::Working, 0)) => {
                    let service = tokio::select! {
                        biased;
                        _ = self.closed.cancelled() => return Err(SHUTDOWN),
                        service = service.lock() => service,
                    };
                    let state = self.state.lock();
                    if state.indexing_seed == phase {
                        if self.closed.is_cancelled() || shutdown.load(Ordering::Acquire) {
                            return Err(SHUTDOWN);
                        }
                        let service = service
                            .as_ref()
                            .filter(|service| service.is_available())
                            .ok_or("CodeGraph is unavailable")?;
                        if service.is_initial_index_done() && service.queue_len() == 0 {
                            return Ok(());
                        }
                    }
                }
                Some((IndexingState::Indexing | IndexingState::Working, _)) => {}
            }
            tokio::select! {
                biased;
                _ = self.closed.cancelled() => return Err(SHUTDOWN),
                result = changed.changed() => result.map_err(|_| SHUTDOWN)?,
            }
        }
    }

    pub fn project_indexing(
        &self,
        generation: u64,
        phase: IndexingState,
        queued: usize,
        update: Option<IndexingMetadata>,
    ) -> bool {
        let mut state = self.state.lock();
        if state.workspace_generation != generation {
            return false;
        }
        state.indexing_origin.get_or_insert(generation);
        state.indexing_seed = Some((phase, queued));
        if let Some(graph) = update {
            state.indexing_graph = Some(graph);
            self.publish_indexing_locked(&mut state);
        }
        true
    }

    pub(crate) fn project_file_index(
        &self,
        generation: u64,
        status: Option<crate::file_index::FileIndexStatus>,
    ) {
        let mut state = self.state.lock();
        if state.workspace_generation == generation && !self.closed.is_cancelled() {
            state.indexing_files = status;
            self.publish_indexing_locked(&mut state);
        }
    }

    fn publish_indexing_locked(&self, state: &mut State) {
        let graph = state.indexing_graph.clone().or_else(|| {
            state.indexing_files.as_ref()?;
            let (phase, queued) = state.indexing_seed.unwrap_or_default();
            Some(IndexingMetadata::workspace_seed(phase, queued))
        });
        let payload = graph.and_then(|graph| {
            indexing_payload(&graph.with_file_index(state.indexing_files.clone()))
        });
        self.replace_locked(state, Section::Indexing, payload);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn reset_workspace(&self) {
        self.reset_workspace_with(|| {});
    }

    pub(super) fn reset_workspace_with(&self, invalidate: impl FnOnce()) {
        let mut state = self.state.lock();
        invalidate();
        state.workspace_generation = state.workspace_generation.wrapping_add(1);
        self.published_workspace
            .store(state.workspace_generation, Ordering::SeqCst);
        state.cursor = Cursor {
            epoch: Uuid::new_v4(),
            seq: 0,
        };
        state.indexing_files = None;
        state.indexing_graph = state
            .indexing_seed
            .map(|(phase, queued)| IndexingMetadata::workspace_seed(phase, queued));
        state.sections = Sections {
            indexing: state.indexing_graph.as_ref().and_then(indexing_payload),
            ..Sections::default()
        };
        state.replay.clear();
        state.replay_bytes = 0;
        self.changed.send_replace(state.cursor);
        self.workspace_changed
            .send_replace(state.workspace_generation);
    }

    fn replace(&self, section: Section, value: Option<Payload>) {
        let mut state = self.state.lock();
        self.replace_locked(&mut state, section, value);
    }

    fn replace_locked(&self, state: &mut State, section: Section, value: Option<Payload>) {
        let current = state.sections.get_mut(section);
        if current.as_deref().map(RawValue::get) == value.as_deref().map(RawValue::get) {
            return;
        }
        *current = value.clone();
        self.push_change_locked(state, section, value);
    }

    fn push_change_locked(&self, state: &mut State, section: Section, value: Option<Payload>) {
        if state.cursor.seq == u64::MAX {
            state.cursor = Cursor {
                epoch: Uuid::new_v4(),
                seq: 0,
            };
            state.replay.clear();
            state.replay_bytes = 0;
        }
        state.cursor.seq += 1;
        let change = Change {
            schema_version: 1,
            section,
            value,
        };
        let bytes = change.bytes();
        while state.replay.len() == REPLAY_COUNT || state.replay_bytes + bytes > REPLAY_BYTES {
            let Some(evicted) = state.replay.pop_front() else {
                break;
            };
            state.replay_bytes -= evicted.bytes();
        }
        state.replay_bytes += bytes;
        state.replay.push_back(change);
        self.changed.send_replace(state.cursor);
    }

    /// The snapshot-and-change stream of the (unmounted) SSE subscription; only tests drive it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn subscribe(
        self: &Arc<Self>,
        mut resume: Option<Cursor>,
    ) -> Option<impl Stream<Item = Result<Event, axum::Error>> + Send + 'static> {
        let permit = self.subscribers.clone().try_acquire_owned().ok()?;
        let mut changed = self.changed.subscribe();
        let hub = self.clone();
        Some(async_stream::try_stream! {
            let _permit = permit;
            while !hub.closed.is_cancelled() {
                let _ = *changed.borrow_and_update();
                let next = hub.state.lock().next(resume);
                if let Some(frame) = next {
                    resume = Some(frame.cursor());
                    yield frame.into_event()?;
                } else {
                    tokio::select! {
                        _ = hub.closed.cancelled() => break,
                        result = changed.changed() => {
                            if result.is_err() { break; }
                        }
                    }
                }
            }
        })
    }
}

fn indexing_payload(value: &IndexingMetadata) -> Option<Payload> {
    match serde_json::value::to_raw_value(value) {
        Ok(payload) if payload.get().len() <= MAX_SECTION_BYTES => Some(Arc::from(payload)),
        _ => {
            tracing::warn!("client-state indexing projection exceeded its transport budget or failed serialization");
            None
        }
    }
}
