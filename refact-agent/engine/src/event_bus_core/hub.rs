use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine};
use parking_lot::Mutex;
use refact_runtime_api::event_bus::*;
use serde::Serialize;
use serde_json::value::RawValue;
use serde_json::Value;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{Instant, Interval, MissedTickBehavior};
use uuid::Uuid;

use super::admission::Audience;

const MAX_CONNECTIONS: usize = 256;
const MAX_KEYS: usize = 4096;
const GLOBAL_REPLAY_BYTES: usize = 32 * 1024 * 1024;
const MAX_SNAPSHOT_BYTES: usize = 64 * 1024 * 1024;
const GLOBAL_SNAPSHOT_BYTES: usize = 256 * 1024 * 1024;
const CHUNK_BYTES: usize = 180 * 1024;
const MAX_CONTROL_QUEUE: usize = MAX_PENDING_BYTES / MAX_RECORD_BYTES;
const FRAME_OVERHEAD: usize = 2048;
const MAX_PAYLOAD_DEPTH: usize = 96;
pub const BROKER_MAX_TOPICS: usize = 2048;
pub const BROKER_MAX_CONTROL_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Partition {
    Daemon,
    Project,
    Principal(String),
}

#[derive(Clone)]
pub struct Principal {
    id: String,
    browser_topics_allowed: bool,
}

impl Principal {
    pub fn new(id: String) -> Self {
        Self {
            id,
            browser_topics_allowed: true,
        }
    }

    pub fn restrict_browser_topics(mut self) -> Self {
        self.browser_topics_allowed = false;
        self
    }

    fn same_actor(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

fn is_browser_topic(topic: Topic) -> bool {
    matches!(
        topic,
        Topic::BrowserFrame | Topic::BrowserStatus | Topic::BrowserSelection
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
    topics: usize,
}

impl Limits {
    pub const CLIENT: Self = Self {
        topics: MAX_TOPICS,
    };
    pub const BROKER: Self = Self {
        topics: BROKER_MAX_TOPICS,
    };
}

#[derive(Clone, Debug)]
pub enum PublishError {
    Encode,
    Capacity,
    InvalidRemoteRecord,
    Gap,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Lane(Partition, TopicKey);

pub fn is_log(key: &TopicKey) -> bool {
    matches!(key.topic, Topic::DaemonLogs | Topic::ProjectLogs)
}

struct Blob(Box<RawValue>);

impl Blob {
    fn encode(data: &impl Serialize) -> Result<Self, PublishError> {
        let raw = serde_json::value::to_raw_value(data).map_err(|_| PublishError::Encode)?;
        if too_deep(raw.get().as_bytes()) {
            return Err(PublishError::Encode);
        }
        Ok(Self(raw))
    }

    fn decode(bytes: Vec<u8>) -> Result<Self, PublishError> {
        if too_deep(&bytes) {
            return Err(PublishError::InvalidRemoteRecord);
        }
        String::from_utf8(bytes)
            .ok()
            .and_then(|text| RawValue::from_string(text).ok())
            .map(Self)
            .ok_or(PublishError::InvalidRemoteRecord)
    }

    fn bytes(&self) -> &[u8] {
        self.0.get().as_bytes()
    }

    fn len(&self) -> usize {
        self.0.get().len()
    }

    fn fits_record(&self) -> bool {
        self.len() <= MAX_RECORD_BYTES - FRAME_OVERHEAD
    }
}

fn too_deep(json: &[u8]) -> bool {
    let (mut depth, mut string, mut escaped) = (0usize, false, false);
    for &byte in json {
        if string {
            match (escaped, byte) {
                (true, _) => escaped = false,
                (false, b'\\') => escaped = true,
                (false, b'"') => string = false,
                _ => {}
            }
            continue;
        }
        match byte {
            b'"' => string = true,
            b'[' | b'{' => {
                depth += 1;
                if depth > MAX_PAYLOAD_DEPTH {
                    return true;
                }
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    false
}

type Payload = Arc<Blob>;

struct Replay {
    order: u64,
    seq: Seq,
    kind: DataType,
    payload: Payload,
    bytes: usize,
}

struct TopicState {
    cursor: Cursor,
    snapshot: Option<Payload>,
    snapshot_seq: Seq,
    audience: Option<Arc<Audience>>,
    replay: VecDeque<Replay>,
    replay_bytes: usize,
    awaiting_remote_cut: bool,
    gap_reason: Option<GapReason>,
}

impl TopicState {
    fn new(cursor: Cursor, snapshot: Option<Payload>) -> Self {
        Self {
            snapshot_seq: cursor.seq,
            audience: None,
            cursor,
            snapshot,
            replay: VecDeque::new(),
            replay_bytes: 0,
            awaiting_remote_cut: false,
            gap_reason: None,
        }
    }

    fn can_resume(&self, cursor: &Cursor) -> bool {
        self.cursor.epoch == cursor.epoch
            && self
                .cursor
                .seq
                .0
                .checked_sub(cursor.seq.0)
                .is_some_and(|distance| distance <= self.replay.len() as u64)
    }

    fn anchor(&self) -> Cursor {
        Cursor {
            epoch: self.cursor.epoch.clone(),
            seq: self.snapshot_seq,
        }
    }

    fn anchored(&self) -> bool {
        self.snapshot.is_some() && self.can_resume(&self.anchor())
    }

    fn prune(&mut self) -> usize {
        let len = self.replay.pop_front().map_or(0, |r| r.bytes);
        self.replay_bytes -= len;
        len
    }

    fn retire_snapshot(&mut self) -> usize {
        let Some(record) = self
            .replay
            .iter_mut()
            .rev()
            .find(|record| record.seq == self.snapshot_seq && record.bytes == FRAME_OVERHEAD)
        else {
            return 0;
        };
        let added = record.payload.len();
        record.bytes += added;
        self.replay_bytes += added;
        added
    }
}

struct RemoteSnapshot {
    id: u64,
    cursor: Cursor,
    begin: SnapshotBegin,
    next: usize,
    bytes: Vec<u8>,
}

struct Subscription {
    lane: Lane,
    cursor: Option<Cursor>,
    chunk: Option<ChunkPosition>,
    gap_for: Option<Cursor>,
    waiting_snapshot: bool,
    unavailable_for: Option<Cursor>,
    credits: Option<Credits>,
}

const ACK_TIMEOUT: Duration = Duration::from_millis(ACK_TIMEOUT_MS);

struct Credits {
    limit: usize,
    sent: VecDeque<(Seq, Instant)>,
    last_progress: Instant,
}

impl Credits {
    fn new(limit: u32, now: Instant) -> Self {
        Self {
            limit: limit as usize,
            sent: VecDeque::with_capacity(limit as usize),
            last_progress: now,
        }
    }

    fn exhausted(&self) -> bool {
        self.sent.len() >= self.limit
    }

    fn deadline(&self) -> Option<Instant> {
        let oldest = self.sent.front().filter(|_| self.exhausted())?.1;
        Some(self.last_progress.max(oldest) + ACK_TIMEOUT)
    }

    fn regrant(&mut self, now: Instant) {
        if self.deadline().is_some_and(|deadline| deadline <= now) {
            self.last_progress = now;
            if let Some((seq, _)) = self.sent.pop_front() {
                tracing::debug!(%seq, "regranting an event bus frame credit after ack timeout");
            }
        }
    }

    fn ack(&mut self, seq: Seq, now: Instant) -> bool {
        let Some(index) = self.sent.iter().position(|(sent, _)| *sent == seq) else {
            return false;
        };
        self.sent.remove(index);
        self.last_progress = now;
        true
    }

    fn cancel(&mut self, seq: Seq) {
        if let Some(index) = self.sent.iter().rposition(|(sent, _)| *sent == seq) {
            self.sent.remove(index);
        }
    }
}

struct ChunkPosition {
    cursor: Cursor,
    next: usize,
}

#[derive(Default)]
struct Watch {
    subscribers: usize,
    waiting: usize,
    demand: u64,
}

type Watched = BTreeMap<Lane, Watch>;

fn watch_lane(watched: &mut Watched, sub: &Subscription) {
    let entry = watched.entry(sub.lane.clone()).or_default();
    entry.subscribers += 1;
    entry.waiting += usize::from(sub.waiting_snapshot);
}

fn unwatch_lane(watched: &mut Watched, sub: &Subscription) -> bool {
    let Some(entry) = watched.get_mut(&sub.lane) else {
        return false;
    };
    entry.subscribers -= 1;
    entry.waiting -= usize::from(sub.waiting_snapshot);
    if entry.subscribers > 0 {
        return false;
    }
    watched.remove(&sub.lane);
    true
}

struct Client {
    principal: Principal,
    project: Option<String>,
    limits: Limits,
    revision: u64,
    request: Option<ControlRequest>,
    request_invalidated: bool,
    control: VecDeque<ControlRecord>,
    errors: BTreeMap<TopicKey, ErrorCode>,
    subscriptions: VecDeque<Subscription>,
    closing: Option<ErrorCode>,
    drained_at: Instant,
}

impl Client {
    fn shut(&mut self, code: ErrorCode, watched: &mut Watched, released: &mut Vec<Lane>) {
        self.closing = Some(code);
        self.control.clear();
        self.errors.clear();
        for sub in self.subscriptions.drain(..) {
            if unwatch_lane(watched, &sub) {
                released.push(sub.lane);
            }
        }
    }

    fn drop_key(
        &mut self,
        key: &TopicKey,
        watched: &mut Watched,
        released: &mut Vec<Lane>,
    ) -> bool {
        let before = self.subscriptions.len();
        self.subscriptions.retain(|sub| {
            if &sub.lane.1 != key {
                return true;
            }
            if unwatch_lane(watched, sub) {
                released.push(sub.lane.clone());
            }
            false
        });
        let dropped = before != self.subscriptions.len();
        self.request_invalidated |= dropped;
        dropped
    }

    fn report(
        &mut self,
        key: &TopicKey,
        code: ErrorCode,
        watched: &mut Watched,
        released: &mut Vec<Lane>,
    ) {
        if !self.errors.contains_key(key) && self.errors.len() >= self.limits.topics * 2 {
            self.shut(ErrorCode::SlowConsumer, watched, released);
        } else {
            self.errors.insert(key.clone(), code);
        }
    }

    fn reject(
        &mut self,
        key: &TopicKey,
        code: ErrorCode,
        request_id: u64,
        watched: &mut Watched,
        released: &mut Vec<Lane>,
    ) {
        if self.control.len() >= MAX_CONTROL_QUEUE {
            self.shut(ErrorCode::SlowConsumer, watched, released);
        } else {
            self.control
                .push_back(ControlRecord::TopicError(TopicError {
                    topic: key.topic,
                    scope: key.scope.clone(),
                    code,
                    request_id: Some(request_id),
                }));
        }
    }
}

struct State {
    absent_epoch: String,
    topics: BTreeMap<Lane, TopicState>,
    remote_snapshots: BTreeMap<Lane, RemoteSnapshot>,
    clients: BTreeMap<String, Client>,
    watched: Watched,
    replay_bytes: usize,
    snapshot_bytes: usize,
    remote_bytes: usize,
    order: u64,
    demand: u64,
    remote_ids: u64,
    closed: bool,
}

type DeliveryGuard = Box<dyn Fn(&TopicKey) -> bool + Send + Sync>;

pub struct Hub {
    state: Mutex<State>,
    changes: watch::Sender<u64>,
    interests: watch::Sender<u64>,
    capacity: watch::Sender<u64>,
    producer_handles: Mutex<Option<Vec<JoinHandle<()>>>>,
    shutdown: watch::Sender<bool>,
    delivery_guards: parking_lot::RwLock<Vec<DeliveryGuard>>,
}

struct StateWrite<'a> {
    state: parking_lot::MutexGuard<'a, State>,
    capacity: &'a watch::Sender<u64>,
    before: (usize, usize),
}

impl StateWrite<'_> {
    fn signal_capacity_release(&mut self) {
        let after = (self.state.topics.len(), self.state.snapshot_bytes);
        if after.0 < self.before.0 || after.1 < self.before.1 {
            wake(self.capacity);
        }
        self.before = after;
    }
}

impl Deref for StateWrite<'_> {
    type Target = State;

    fn deref(&self) -> &State {
        &self.state
    }
}

impl DerefMut for StateWrite<'_> {
    fn deref_mut(&mut self) -> &mut State {
        &mut self.state
    }
}

impl Drop for StateWrite<'_> {
    fn drop(&mut self) {
        self.signal_capacity_release();
    }
}

pub enum LogSnapshot {
    Stale,
    Ready,
    Unavailable { retry_after: Option<u64> },
}

pub struct Connection {
    hub: Arc<Hub>,
    id: String,
    changes: watch::Receiver<u64>,
    heartbeat: Interval,
    heartbeat_deadline: Instant,
}

fn epoch() -> String {
    Uuid::new_v4().to_string()
}

fn wake(signal: &watch::Sender<u64>) {
    signal.send_modify(|n| *n = n.wrapping_add(1));
}

fn json(data: impl Serialize) -> Value {
    serde_json::to_value(data).expect("static event bus payload")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Update {
    Advanced,
    Kept,
}

impl Hub {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                absent_epoch: epoch(),
                topics: BTreeMap::new(),
                remote_snapshots: BTreeMap::new(),
                clients: BTreeMap::new(),
                watched: BTreeMap::new(),
                replay_bytes: 0,
                snapshot_bytes: 0,
                remote_bytes: 0,
                order: 0,
                demand: 0,
                remote_ids: 0,
                closed: false,
            }),
            changes: watch::channel(0).0,
            interests: watch::channel(0).0,
            capacity: watch::channel(0).0,
            producer_handles: Mutex::new(Some(Vec::new())),
            shutdown: watch::channel(false).0,
            delivery_guards: parking_lot::RwLock::new(Vec::new()),
        }
    }

    fn write(&self) -> StateWrite<'_> {
        let state = self.state.lock();
        let before = (state.topics.len(), state.snapshot_bytes);
        StateWrite {
            state,
            capacity: &self.capacity,
            before,
        }
    }

    pub fn open(
        self: &Arc<Self>,
        principal: Principal,
        identity: Identity,
    ) -> Result<Connection, ErrorCode> {
        self.open_with(principal, identity, Limits::CLIENT)
    }

    pub fn open_with(
        self: &Arc<Self>,
        principal: Principal,
        identity: Identity,
        limits: Limits,
    ) -> Result<Connection, ErrorCode> {
        let now = Instant::now();
        let mut state = self.write();
        if state.closed {
            return Err(ErrorCode::Shutdown);
        }
        let evicted = state.clients.len() >= MAX_CONNECTIONS && state.evict_undrained(now);
        if state.clients.len() >= MAX_CONNECTIONS {
            return Err(ErrorCode::Unavailable);
        }
        let id = epoch();
        let project = match &identity {
            Identity::Daemon {
                project_id, ..
            } => project_id.clone(),
            Identity::Worker {
                ..
            } => None,
        };
        let hello = ControlRecord::Hello(Hello {
            connection_id: id.clone(),
            identity,
            heartbeat_interval_ms: HEARTBEAT_INTERVAL_MS,
            heartbeat_deadline_ms: HEARTBEAT_DEADLINE_MS,
        });
        state.clients.insert(
            id.clone(),
            Client {
                principal,
                project,
                limits,
                revision: 0,
                request: None,
                request_invalidated: false,
                control: VecDeque::from([hello]),
                errors: BTreeMap::new(),
                subscriptions: VecDeque::new(),
                closing: None,
                drained_at: now,
            },
        );
        drop(state);
        if evicted {
            wake(&self.changes);
            wake(&self.interests);
        }
        let span = Duration::from_millis(HEARTBEAT_INTERVAL_MS);
        let mut heartbeat = tokio::time::interval_at(now + span, span);
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Skip);
        Ok(Connection {
            hub: self.clone(),
            id,
            changes: self.changes.subscribe(),
            heartbeat,
            heartbeat_deadline: now + span,
        })
    }

    pub fn commit(
        &self,
        principal: &Principal,
        request: ControlRequest,
        authorize: impl Fn(&TopicKey) -> Result<Partition, ErrorCode>,
    ) -> Result<SubscriptionAck, ErrorCode> {
        self.commit_with_fresh_snapshots(principal, request, authorize, |_| false)
    }

    pub fn commit_with_fresh_snapshots(
        &self,
        principal: &Principal,
        request: ControlRequest,
        authorize: impl Fn(&TopicKey) -> Result<Partition, ErrorCode>,
        fresh: impl Fn(&TopicKey) -> bool,
    ) -> Result<SubscriptionAck, ErrorCode> {
        if request.request_id == 0
            || request.request_id > MAX_SAFE_INTEGER
            || (request.replace.is_none() && request.reset.is_none())
        {
            return Err(ErrorCode::InvalidControl);
        }
        let mut state = self.write();
        let mut released = Vec::new();
        let result = state.commit(principal, request, authorize, fresh, &mut released);
        let interests_changed = result.is_ok() || !released.is_empty();
        state.forget_unwatched(released);
        drop(state);
        wake(&self.changes);
        if interests_changed {
            wake(&self.interests);
        }
        result
    }

    pub fn ack(&self, principal: &Principal, ack: &AckRequest) -> Result<(), ErrorCode> {
        let browser = is_browser_topic(ack.topic);
        if browser && !principal.browser_topics_allowed {
            return Err(ErrorCode::Unauthorized);
        }
        let now = Instant::now();
        let key = ack.key();
        let acked = self
            .state
            .lock()
            .clients
            .get_mut(&ack.connection_id)
            .filter(|client| {
                client.principal.same_actor(principal)
                    && client.closing.is_none()
                    && (!browser || client.principal.browser_topics_allowed)
            })
            .is_some_and(|client| {
                client
                    .subscriptions
                    .iter_mut()
                    .filter(|sub| sub.lane.1 == key)
                    .filter_map(|sub| sub.credits.as_mut())
                    .any(|credits| credits.ack(ack.seq, now))
            });
        if !acked {
            return Err(ErrorCode::NotFound);
        }
        wake(&self.changes);
        Ok(())
    }

    pub fn owns_connection(&self, principal: &Principal, connection_id: &str) -> bool {
        self.state
            .lock()
            .clients
            .get(connection_id)
            .is_some_and(|client| {
                client.principal.same_actor(principal) && client.closing.is_none()
            })
    }

    pub fn subscribed(&self, connection_id: &str, key: &TopicKey) -> bool {
        self.state
            .lock()
            .clients
            .get(connection_id)
            .is_some_and(|client| {
                client.closing.is_none()
                    && client
                        .subscriptions
                        .iter()
                        .any(|sub| &sub.lane.1 == key && !sub.waiting_snapshot)
            })
    }

    pub fn current_keys(&self, connection_id: &str) -> BTreeSet<TopicKey> {
        self.state
            .lock()
            .clients
            .get(connection_id)
            .filter(|client| client.closing.is_none())
            .map(|client| {
                client
                    .subscriptions
                    .iter()
                    .map(|sub| sub.lane.1.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn keep_producer(&self, handle: JoinHandle<()>) {
        let mut handles = self.producer_handles.lock();
        if let Some(handles) = handles.as_mut() {
            handles.retain(|task| !task.is_finished());
            handles.push(handle);
        } else {
            handle.abort();
        }
    }

    pub fn set_key_delivery_guard(
        &self,
        guard: impl Fn(&TopicKey) -> bool + Send + Sync + 'static,
    ) {
        self.delivery_guards.write().push(Box::new(guard));
    }

    pub fn shutdown_receiver(&self) -> watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    pub fn close(&self) {
        self.shutdown.send_replace(true);
        if let Some(handles) = self.producer_handles.lock().take() {
            for handle in handles {
                handle.abort();
            }
        }
        let mut state = self.write();
        state.closed = true;
        let mut released = Vec::new();
        let State {
            clients,
            watched,
            ..
        } = &mut *state;
        for client in clients.values_mut() {
            client.shut(ErrorCode::Shutdown, watched, &mut released);
        }
        state.forget_unwatched(released);
        drop(state);
        wake(&self.changes);
        wake(&self.interests);
    }

    pub fn revoke_key(&self, key: &TopicKey) {
        let mut state = self.write();
        let mut released = Vec::new();
        let State {
            clients,
            watched,
            ..
        } = &mut *state;
        for client in clients.values_mut().filter(|c| c.closing.is_none()) {
            if client.drop_key(key, watched, &mut released) {
                client.report(key, ErrorCode::Revoked, watched, &mut released);
            }
        }
        state.fence(|lane| &lane.1 == key);
        state.forget_unwatched(released);
        drop(state);
        wake(&self.changes);
        wake(&self.interests);
    }

    pub fn revoke_connection(&self, connection_id: &str) {
        self.close_connection(connection_id, ErrorCode::Revoked);
    }

    /// Let the client reconnect from its last delivered cursor after an unstable authorization cut.
    pub fn restart_connection(&self, connection_id: &str) {
        self.close_connection(connection_id, ErrorCode::Unavailable);
    }

    fn close_connection(&self, connection_id: &str, code: ErrorCode) {
        let mut state = self.write();
        let mut released = Vec::new();
        let State {
            clients,
            watched,
            ..
        } = &mut *state;
        if let Some(client) = clients
            .get_mut(connection_id)
            .filter(|c| c.closing.is_none())
        {
            client.shut(code, watched, &mut released);
        }
        state.forget_unwatched(released);
        drop(state);
        wake(&self.changes);
        wake(&self.interests);
    }

    pub fn revoke_connection_key(&self, connection_id: &str, key: &TopicKey) {
        self.deny(connection_id, key, ErrorCode::Revoked);
    }

    fn deny(&self, connection_id: &str, key: &TopicKey, code: ErrorCode) {
        let mut state = self.write();
        let mut released = Vec::new();
        let State {
            clients,
            watched,
            ..
        } = &mut *state;
        if let Some(client) = clients
            .get_mut(connection_id)
            .filter(|client| client.closing.is_none())
        {
            if client.drop_key(key, watched, &mut released) {
                client.report(key, code, watched, &mut released);
            }
        }
        state.forget_unwatched(released);
        drop(state);
        wake(&self.changes);
        wake(&self.interests);
    }

    pub fn revoke_project(&self, project: &str) {
        let matches = |key: &TopicKey| matches!(&key.scope, Scope::Project { project_id, .. } if project_id == project);
        let mut state = self.write();
        let mut released = Vec::new();
        let State {
            clients,
            watched,
            ..
        } = &mut *state;
        for client in clients.values_mut().filter(|c| c.closing.is_none()) {
            if client.project.as_deref() == Some(project) {
                client.shut(ErrorCode::Revoked, watched, &mut released);
                continue;
            }
            let keys: BTreeSet<TopicKey> = client
                .subscriptions
                .iter()
                .filter(|sub| matches(&sub.lane.1))
                .map(|sub| sub.lane.1.clone())
                .collect();
            for key in keys {
                if client.closing.is_some() {
                    break;
                }
                client.drop_key(&key, watched, &mut released);
                client.report(&key, ErrorCode::Revoked, watched, &mut released);
            }
        }
        state.fence(|lane| matches(&lane.1));
        state.forget_unwatched(released);
        drop(state);
        wake(&self.changes);
        wake(&self.interests);
    }

    pub fn topic_error(&self, key: &TopicKey, code: ErrorCode) {
        let mut state = self.write();
        let mut released = Vec::new();
        let State {
            clients,
            watched,
            ..
        } = &mut *state;
        for client in clients
            .values_mut()
            .filter(|c| c.closing.is_none() && c.subscriptions.iter().any(|s| &s.lane.1 == key))
        {
            client.report(key, code, watched, &mut released);
        }
        let closed = !released.is_empty();
        state.forget_unwatched(released);
        drop(state);
        wake(&self.changes);
        if closed {
            wake(&self.interests);
        }
    }

    pub fn interests(&self) -> Vec<(Partition, TopicKey)> {
        self.state
            .lock()
            .watched
            .keys()
            .map(|lane| (lane.0.clone(), lane.1.clone()))
            .collect()
    }

    pub fn demand(&self, partition: &Partition, key: &TopicKey) -> Option<u64> {
        let lane = Lane(partition.clone(), key.clone());
        self.state
            .lock()
            .watched
            .get(&lane)
            .map(|watch| watch.demand)
    }

    pub fn log_demands(&self) -> Vec<((Partition, TopicKey), u64)> {
        self.state
            .lock()
            .watched
            .iter()
            .filter(|(lane, _)| is_log(&lane.1))
            .map(|(lane, watch)| ((lane.0.clone(), lane.1.clone()), watch.demand))
            .collect()
    }

    pub fn capacity_changes(&self) -> watch::Receiver<u64> {
        self.capacity.subscribe()
    }

    pub fn needs_checkpoint(&self, partition: &Partition, key: &TopicKey) -> bool {
        self.checkpoint_needed(partition, key, false)
    }

    pub fn needs_upstream_checkpoint(&self, partition: &Partition, key: &TopicKey) -> bool {
        self.checkpoint_needed(partition, key, true)
    }

    fn checkpoint_needed(&self, partition: &Partition, key: &TopicKey, upstream: bool) -> bool {
        let lane = Lane(partition.clone(), key.clone());
        let state = self.state.lock();
        let topic = state.topics.get(&lane);
        if upstream && topic.is_some_and(|topic| topic.awaiting_remote_cut) {
            return false;
        }
        topic.is_some_and(|topic| topic.snapshot.is_some() && !topic.anchored())
            || state
                .watched
                .get(&lane)
                .is_some_and(|watch| watch.waiting > 0)
    }

    pub fn finish_remote_checkpoint(&self, partition: &Partition, key: &TopicKey) {
        let lane = Lane(partition.clone(), key.clone());
        let mut state = self.state.lock();
        let changed = state.release_waiting_snapshot(&lane);
        drop(state);
        if changed {
            wake(&self.changes);
        }
    }

    pub fn interest_changes(&self) -> watch::Receiver<u64> {
        self.interests.subscribe()
    }

    pub fn cursor(&self, partition: &Partition, key: &TopicKey) -> Option<Cursor> {
        let state = self.state.lock();
        state
            .topics
            .get(&Lane(partition.clone(), key.clone()))
            .map(|s| s.cursor.clone())
    }

    pub fn replace(
        &self,
        partition: Partition,
        key: TopicKey,
        snapshot: &impl Serialize,
    ) -> Result<(), PublishError> {
        self.publish(partition, key, snapshot, None::<&Value>)
    }

    pub fn publish(
        &self,
        partition: Partition,
        key: TopicKey,
        snapshot: &impl Serialize,
        delta: Option<&impl Serialize>,
    ) -> Result<(), PublishError> {
        if delta.is_some() && scoped_list(&key) {
            return Err(PublishError::Gap);
        }
        let snapshot = Arc::new(Blob::encode(snapshot)?);
        let delta = delta.map(Blob::encode).transpose()?.map(Arc::new);
        if snapshot.len() > MAX_SNAPSHOT_BYTES {
            return Err(PublishError::Capacity);
        }
        let (changed, broke) =
            self.write()
                .publish(Lane(partition, key), snapshot, delta, false)?;
        if broke {
            wake(&self.interests);
        }
        if changed {
            wake(&self.changes);
        }
        Ok(())
    }

    /// Read only a complete local producer cut, never a replay tail or a partial checkpoint.
    pub fn list_source<T: serde::de::DeserializeOwned>(&self, key: &TopicKey) -> Option<T> {
        if key.topic.access_class() != topic_access::AccessClass::OwnList || scoped_list(key) {
            return None;
        }
        let data = {
            let state = self.state.lock();
            let topic = state.topics.get(&Lane(Partition::Project, key.clone()))?;
            if topic.snapshot_seq != topic.cursor.seq {
                return None;
            }
            topic.snapshot.clone()?
        };
        serde_json::from_slice(data.bytes()).ok()
    }

    pub fn list_audience(&self, key: &TopicKey, cursor: &Cursor) -> Option<Arc<Audience>> {
        self.state
            .lock()
            .topics
            .get(&Lane(Partition::Project, key.clone()))
            .filter(|topic| &topic.cursor == cursor)
            .and_then(|topic| topic.audience.clone())
    }

    pub fn complete_list_snapshot(
        &self,
        key: TopicKey,
        demand: u64,
        audience: Arc<Audience>,
        snapshot: Option<&Value>,
    ) -> bool {
        let encoded = snapshot.map(Blob::encode).transpose();
        let lane = Lane(Partition::Project, key);
        let mut state = self.write();
        if !scoped_list(&lane.1)
            || !audience.allows(&lane.1)
            || state
                .watched
                .get(&lane)
                .is_none_or(|watch| watch.demand != demand)
        {
            return false;
        }
        let previous = state
            .topics
            .get(&lane)
            .and_then(|topic| topic.audience.as_deref());
        let audience_changed =
            previous.is_none_or(|old| !old.same_access(&audience) || !old.same_sources(&audience));
        let result = match encoded {
            Ok(Some(data)) => state.publish(lane.clone(), Arc::new(data), None, audience_changed),
            _ => Err(PublishError::Gap),
        };
        let changed = match result {
            Ok((changed, _)) => changed,
            Err(_)
                if !audience_changed
                    && state
                        .topics
                        .get(&lane)
                        .is_some_and(|s| s.snapshot.is_none()) =>
            {
                state.release_waiting_snapshot(&lane)
            }
            Err(_) => {
                state.mark_gap(lane.clone(), GapReason::SourceLag);
                state.release_waiting_snapshot(&lane);
                true
            }
        };
        if let Some(topic) = state.topics.get_mut(&lane) {
            topic.audience = Some(audience);
        }
        drop(state);
        if changed {
            wake(&self.changes);
        }
        result.is_ok()
    }

    pub fn complete_log_snapshot(
        &self,
        partition: Partition,
        key: TopicKey,
        demand: u64,
        projection: Option<&impl Serialize>,
    ) -> LogSnapshot {
        let snapshot = projection.map(Blob::encode).transpose();
        let lane = Lane(partition, key);
        let mut state = self.write();
        if !is_log(&lane.1)
            || state
                .watched
                .get(&lane)
                .is_none_or(|watch| watch.demand != demand)
        {
            return LogSnapshot::Stale;
        }
        let result = match snapshot {
            Ok(Some(snapshot)) => state.publish(lane.clone(), Arc::new(snapshot), None, false),
            Ok(None) => Err(PublishError::Gap),
            Err(error) => Err(error),
        };
        match result {
            Ok((changed, broke)) => {
                drop(state);
                if broke {
                    wake(&self.interests);
                }
                if changed {
                    wake(&self.changes);
                }
                LogSnapshot::Ready
            }
            Err(error) => {
                let capacity = matches!(error, PublishError::Capacity);
                if state
                    .topics
                    .get(&lane)
                    .is_some_and(|topic| topic.snapshot.is_some())
                {
                    let reason = if capacity {
                        GapReason::RetentionBoundary
                    } else {
                        GapReason::SourceLag
                    };
                    state.mark_gap(lane.clone(), reason);
                }
                state.release_waiting_snapshot(&lane);
                let retry_after = capacity.then(|| {
                    state.signal_capacity_release();
                    *self.capacity.borrow()
                });
                drop(state);
                wake(&self.changes);
                LogSnapshot::Unavailable {
                    retry_after,
                }
            }
        }
    }

    pub fn publish_delta(
        &self,
        partition: Partition,
        key: TopicKey,
        delta: &impl Serialize,
    ) -> Result<(), PublishError> {
        if scoped_list(&key) {
            return Err(PublishError::Gap);
        }
        let blob = Arc::new(Blob::encode(delta)?);
        if !blob.fits_record() {
            return Err(PublishError::Gap);
        }
        let mut state = self.state.lock();
        let lane = Lane(partition, key);
        let old = state.topics.get(&lane).ok_or(PublishError::Gap)?;
        let next = old.cursor.seq.0.checked_add(1).ok_or(PublishError::Gap)?;
        if old.snapshot.is_none()
            || (lane.1.topic != Topic::ChatThread
                && would_evict_anchor(old, next, blob.len() + FRAME_OVERHEAD))
        {
            return Err(PublishError::Gap);
        }
        let cursor = Cursor {
            epoch: old.cursor.epoch.clone(),
            seq: Seq(next),
        };
        let broke = state.append(lane, cursor, DataType::Delta, blob);
        drop(state);
        if broke {
            wake(&self.interests);
        }
        wake(&self.changes);
        Ok(())
    }

    pub fn reset(
        &self,
        partition: Partition,
        key: TopicKey,
        snapshot: &impl Serialize,
    ) -> Result<(), PublishError> {
        let snapshot = Arc::new(Blob::encode(snapshot)?);
        let cursor = Cursor {
            epoch: epoch(),
            seq: Seq(0),
        };
        let lane = Lane(partition, key);
        let mut state = self.write();
        state.set_snapshot(lane.clone(), cursor, snapshot)?;
        state.release_waiting_snapshot(&lane);
        drop(state);
        wake(&self.changes);
        Ok(())
    }

    pub fn forget(&self, partition: Partition, key: &TopicKey) {
        let mut state = self.write();
        let lane = Lane(partition, key.clone());
        state.remove(&lane);
        state.remove_remote(&lane);
        drop(state);
        wake(&self.changes);
    }

    pub fn checkpoint(
        &self,
        partition: Partition,
        key: TopicKey,
        snapshot: &impl Serialize,
    ) -> Result<(), PublishError> {
        self.replace(partition, key, snapshot)
    }

    pub fn checkpoint_unavailable(&self, partition: Partition, key: TopicKey) {
        let lane = Lane(partition, key);
        let mut state = self.write();
        if let Some(old) = state.topics.get(&lane) {
            let next = Cursor {
                epoch: old.cursor.epoch.clone(),
                seq: Seq(old.cursor.seq.0.saturating_add(1)),
            };
            state.remove(&lane);
            let mut topic = TopicState::new(next, None);
            if lane.1.topic != Topic::BrowserFrame {
                topic.gap_reason = Some(GapReason::RetentionBoundary);
            }
            state.topics.insert(lane.clone(), topic);
        }
        state.release_waiting_snapshot(&lane);
        drop(state);
        wake(&self.changes);
    }

    pub fn invalidate_project_sources(&self, project: &str, reason: GapReason) {
        let mut state = self.write();
        let matches = |lane: &Lane| {
            !matches!(lane.1.topic, Topic::WorkerHealth | Topic::ProjectLogs)
                && matches!(&lane.1.scope, Scope::Project { project_id, .. } if project_id == project)
        };
        let lanes: Vec<_> = state
            .topics
            .keys()
            .chain(state.remote_snapshots.keys())
            .filter(|lane| matches(lane))
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        for lane in lanes {
            state.mark_gap(lane, reason);
        }
        drop(state);
        wake(&self.changes);
    }

    pub fn invalidate(&self, partition: Partition, key: TopicKey, reason: GapReason) {
        let mut state = self.write();
        state.mark_gap(Lane(partition, key), reason);
        drop(state);
        wake(&self.changes);
    }

    pub fn ingest(&self, partition: Partition, record: DataEnvelope) -> Result<(), PublishError> {
        if !wire_id(&record.epoch, 128) {
            return Err(PublishError::InvalidRemoteRecord);
        }
        let lane = Lane(
            partition,
            TopicKey {
                topic: record.topic,
                scope: record.scope,
            },
        );
        let cursor = Cursor {
            epoch: record.epoch,
            seq: record.seq,
        };
        let broke = match record.data_type {
            DataType::Snapshot => {
                let snapshot = Arc::new(Blob::encode(&record.payload)?);
                if !snapshot.fits_record() {
                    return Err(PublishError::InvalidRemoteRecord);
                }
                let mut state = self.write();
                state.remove_remote(&lane);
                match state.set_snapshot(lane.clone(), cursor.clone(), snapshot.clone())? {
                    Update::Advanced => state.append(lane, cursor, DataType::Snapshot, snapshot),
                    Update::Kept => false,
                }
            }
            DataType::Delta => {
                if scoped_list(&lane.1) {
                    return Err(PublishError::InvalidRemoteRecord);
                }
                let blob = Arc::new(Blob::encode(&record.payload)?);
                if !blob.fits_record() {
                    return Err(PublishError::InvalidRemoteRecord);
                }
                let mut state = self.state.lock();
                let old = state.topics.get_mut(&lane).ok_or(PublishError::Gap)?;
                if old.cursor.epoch == cursor.epoch && cursor.seq <= old.cursor.seq {
                    return Ok(());
                }
                if old.cursor.epoch != cursor.epoch
                    || old.cursor.seq.0.checked_add(1) != Some(cursor.seq.0)
                    || old.snapshot.is_none()
                {
                    return Err(PublishError::Gap);
                }
                if would_evict_anchor(old, cursor.seq.0, blob.len() + FRAME_OVERHEAD) {
                    if lane.1.topic != Topic::ChatThread {
                        return Err(PublishError::Gap);
                    }
                    old.awaiting_remote_cut = true;
                }
                state.append(lane, cursor, DataType::Delta, blob)
            }
            DataType::Unavailable | DataType::Gap => {
                let reason = if record.data_type == DataType::Gap {
                    Some(
                        serde_json::from_value::<GapPayload>(record.payload)
                            .map_err(|_| PublishError::InvalidRemoteRecord)?
                            .reason,
                    )
                } else {
                    None
                };
                let mut state = self.write();
                state.remove(&lane);
                state.remove_remote(&lane);
                if state.watched.contains_key(&lane) {
                    if state.topics.len() >= MAX_KEYS {
                        return Err(PublishError::Capacity);
                    }
                    let mut entry = TopicState::new(cursor, None);
                    entry.gap_reason = reason;
                    state.topics.insert(lane, entry);
                }
                false
            }
            DataType::SnapshotBegin => {
                let begin: SnapshotBegin = serde_json::from_value(record.payload)
                    .map_err(|_| PublishError::InvalidRemoteRecord)?;
                if begin.byte_length == 0
                    || begin.byte_length > MAX_SNAPSHOT_BYTES
                    || begin.chunk_count == 0
                    || begin.chunk_count > MAX_SNAPSHOT_BYTES.div_ceil(CHUNK_BYTES)
                {
                    return Err(PublishError::Capacity);
                }
                let mut state = self.state.lock();
                state.remove_remote(&lane);
                if state.remote_snapshots.len() >= MAX_KEYS
                    || state.remote_bytes + begin.byte_length > GLOBAL_SNAPSHOT_BYTES
                {
                    return Err(PublishError::Capacity);
                }
                state.remote_bytes += begin.byte_length;
                state.remote_ids += 1;
                let id = state.remote_ids;
                state.remote_snapshots.insert(
                    lane,
                    RemoteSnapshot {
                        id,
                        cursor,
                        begin,
                        next: 0,
                        bytes: Vec::new(),
                    },
                );
                false
            }
            DataType::SnapshotChunk => {
                let chunk: SnapshotChunk = serde_json::from_value(record.payload)
                    .map_err(|_| PublishError::InvalidRemoteRecord)?;
                if chunk.data.len() > CHUNK_BYTES.div_ceil(3) * 4 {
                    return Err(PublishError::InvalidRemoteRecord);
                }
                let bytes = STANDARD
                    .decode(chunk.data)
                    .map_err(|_| PublishError::InvalidRemoteRecord)?;
                if bytes.is_empty() || bytes.len() > CHUNK_BYTES {
                    return Err(PublishError::InvalidRemoteRecord);
                }
                let mut state = self.state.lock();
                let snapshot = state
                    .remote_snapshots
                    .get_mut(&lane)
                    .ok_or(PublishError::InvalidRemoteRecord)?;
                if snapshot.cursor != cursor
                    || chunk.index != snapshot.next
                    || chunk.index >= snapshot.begin.chunk_count
                    || snapshot.bytes.len() + bytes.len() > snapshot.begin.byte_length
                {
                    return Err(PublishError::InvalidRemoteRecord);
                }
                snapshot.bytes.extend_from_slice(&bytes);
                snapshot.next += 1;
                false
            }
            DataType::SnapshotEnd => {
                let end: SnapshotEnd = serde_json::from_value(record.payload)
                    .map_err(|_| PublishError::InvalidRemoteRecord)?;
                let (id, bytes) = {
                    let mut state = self.state.lock();
                    let snapshot = state
                        .remote_snapshots
                        .get_mut(&lane)
                        .ok_or(PublishError::InvalidRemoteRecord)?;
                    if snapshot.cursor != cursor
                        || snapshot.next != snapshot.begin.chunk_count
                        || end.chunk_count != snapshot.next
                        || snapshot.bytes.len() != snapshot.begin.byte_length
                    {
                        state.remove_remote(&lane);
                        return Err(PublishError::InvalidRemoteRecord);
                    }
                    (snapshot.id, std::mem::take(&mut snapshot.bytes))
                };
                let decoded = Blob::decode(bytes);
                let mut state = self.write();
                if state
                    .remote_snapshots
                    .get(&lane)
                    .is_none_or(|snapshot| snapshot.id != id)
                {
                    return Ok(());
                }
                state.remove_remote(&lane);
                let snapshot = Arc::new(decoded?);
                match state.set_snapshot(lane.clone(), cursor.clone(), snapshot.clone())? {
                    Update::Advanced => state.append(lane, cursor, DataType::Snapshot, snapshot),
                    Update::Kept => false,
                }
            }
        };
        if broke {
            wake(&self.interests);
        }
        wake(&self.changes);
        Ok(())
    }
}

fn would_evict_anchor(old: &TopicState, seq: u64, incoming: usize) -> bool {
    if seq.saturating_sub(old.snapshot_seq.0) > MAX_REPLAY_RECORDS as u64 {
        return true;
    }
    let since = old
        .replay
        .iter()
        .rev()
        .take_while(|r| r.seq > old.snapshot_seq)
        .map(|r| r.bytes)
        .sum::<usize>();
    since + incoming > MAX_REPLAY_BYTES
}

pub fn scoped_list(key: &TopicKey) -> bool {
    key.topic.access_class() == topic_access::AccessClass::OwnList
        && super::keyed::resource_id(key).is_some()
}

fn latest_only(key: &TopicKey) -> bool {
    // A collaboration lane is an invalidation: only its newest cut matters to a reader.
    matches!(key.topic, Topic::BrowserFrame | Topic::ChatCollaboration) || scoped_list(key)
}

pub fn wire_id(s: &str, max: usize) -> bool {
    !s.is_empty()
        && s.len() <= max
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'=' | b'~' | b'/')
        })
}

impl State {
    fn commit(
        &mut self,
        principal: &Principal,
        request: ControlRequest,
        authorize: impl Fn(&TopicKey) -> Result<Partition, ErrorCode>,
        fresh: impl Fn(&TopicKey) -> bool,
        released: &mut Vec<Lane>,
    ) -> Result<SubscriptionAck, ErrorCode> {
        let State {
            clients,
            watched,
            demand,
            ..
        } = self;
        let client = clients
            .get_mut(&request.connection_id)
            .filter(|c| c.principal.same_actor(principal) && c.closing.is_none())
            .ok_or(ErrorCode::NotFound)?;
        let limit = client.limits.topics;
        if request
            .replace
            .as_ref()
            .is_some_and(|keys| keys.len() > limit)
            || request
                .reset
                .as_ref()
                .is_some_and(|keys| keys.len() > limit)
        {
            return Err(ErrorCode::InvalidControl);
        }
        if !principal.browser_topics_allowed || !client.principal.browser_topics_allowed {
            let denied = request
                .replace
                .iter()
                .flatten()
                .map(Interest::key)
                .chain(request.reset.iter().flatten().cloned())
                .find(|key| is_browser_topic(key.topic));
            if let Some(key) = denied {
                let code = ErrorCode::Unauthorized;
                client.reject(&key, code, request.request_id, watched, released);
                return Err(code);
            }
        }
        if let Some(prior) = &client.request {
            if prior == &request && !client.request_invalidated {
                return Ok(SubscriptionAck {
                    request_id: request.request_id,
                    subscription_revision: client.revision,
                });
            }
            if prior != &request && prior.request_id >= request.request_id {
                return Err(ErrorCode::StaleRequest);
            }
        }
        let mut candidate = BTreeMap::new();
        let mut reset = BTreeSet::new();
        for interest in request.replace.iter().flatten() {
            let key = interest.key();
            if interest
                .cursor
                .as_ref()
                .is_some_and(|c| !wire_id(&c.epoch, 128))
            {
                return Err(ErrorCode::InvalidControl);
            }
            if !interest.credits_valid() {
                client.reject(
                    &key,
                    ErrorCode::InvalidControl,
                    request.request_id,
                    watched,
                    released,
                );
                return Err(ErrorCode::InvalidControl);
            }
            let partition = authorize(&key).inspect_err(|code| {
                client.reject(&key, *code, request.request_id, watched, released)
            })?;
            if candidate
                .insert(
                    Lane(partition, key),
                    (interest.cursor.clone(), interest.credits),
                )
                .is_some()
            {
                return Err(ErrorCode::InvalidControl);
            }
        }
        for key in request.reset.iter().flatten() {
            let partition = authorize(key).inspect_err(|code| {
                client.reject(key, *code, request.request_id, watched, released)
            })?;
            if !reset.insert(Lane(partition, key.clone())) {
                return Err(ErrorCode::InvalidControl);
            }
        }
        let proposed = |lane: &Lane| match &request.replace {
            Some(_) => candidate.contains_key(lane),
            None => client.subscriptions.iter().any(|s| &s.lane == lane),
        };
        if reset.iter().any(|lane| !proposed(lane)) {
            return Err(ErrorCode::InvalidControl);
        }
        if client.control.len() >= MAX_CONTROL_QUEUE {
            client.shut(ErrorCode::SlowConsumer, watched, released);
            return Err(ErrorCode::SlowConsumer);
        }
        let mut demanded = Vec::new();
        let now = Instant::now();
        if request.replace.is_some() {
            let mut kept = VecDeque::with_capacity(candidate.len());
            for mut sub in client.subscriptions.drain(..) {
                if let Some((_, credits)) = candidate.remove(&sub.lane) {
                    sub.set_credits(credits, now);
                    kept.push_back(sub);
                } else if unwatch_lane(watched, &sub) {
                    released.push(sub.lane);
                }
            }
            for (lane, (cursor, credits)) in candidate {
                let waiting_snapshot = fresh(&lane.1);
                let sub = Subscription {
                    waiting_snapshot,
                    unavailable_for: None,
                    cursor: if waiting_snapshot && !is_log(&lane.1) {
                        None
                    } else {
                        cursor
                    },
                    chunk: None,
                    gap_for: None,
                    credits: credits.map(|limit| Credits::new(limit, now)),
                    lane,
                };
                watch_lane(watched, &sub);
                demanded.push(sub.lane.clone());
                kept.push_back(sub);
            }
            client.subscriptions = kept;
        }
        for sub in client
            .subscriptions
            .iter_mut()
            .filter(|sub| reset.contains(&sub.lane))
        {
            let waiting_snapshot = fresh(&sub.lane.1);
            if let Some(watch) = watched.get_mut(&sub.lane) {
                watch.waiting = watch.waiting + usize::from(waiting_snapshot)
                    - usize::from(sub.waiting_snapshot);
            }
            sub.waiting_snapshot = waiting_snapshot;
            sub.cursor = None;
            sub.drop_chunk();
            sub.gap_for = None;
            sub.unavailable_for = None;
            demanded.push(sub.lane.clone());
        }
        for lane in demanded {
            client.errors.remove(&lane.1);
            if let Some(watch) = watched.get_mut(&lane) {
                *demand += 1;
                watch.demand = *demand;
            }
        }
        client.revision += 1;
        let ack = SubscriptionAck {
            request_id: request.request_id,
            subscription_revision: client.revision,
        };
        client.request = Some(request);
        client.request_invalidated = false;
        client
            .control
            .push_back(ControlRecord::SubscriptionAck(ack));
        Ok(ack)
    }

    fn fence(&mut self, matches: impl Fn(&Lane) -> bool) {
        let lanes: BTreeSet<Lane> = self
            .topics
            .keys()
            .chain(self.remote_snapshots.keys())
            .filter(|lane| matches(lane))
            .cloned()
            .collect();
        for lane in lanes {
            self.remove(&lane);
            self.remove_remote(&lane);
        }
    }

    fn forget_unwatched(&mut self, lanes: Vec<Lane>) {
        for lane in lanes {
            if self.watched.contains_key(&lane) {
                continue;
            }
            if is_log(&lane.1) || scoped_list(&lane.1) {
                self.remove(&lane);
                self.remove_remote(&lane);
            } else if self
                .topics
                .get(&lane)
                .is_some_and(|topic| topic.snapshot.is_none())
            {
                self.remove(&lane);
            }
        }
    }

    fn evict_undrained(&mut self, now: Instant) -> bool {
        let deadline = Duration::from_millis(HEARTBEAT_DEADLINE_MS);
        let stale: Vec<String> = self
            .clients
            .iter()
            .filter(|(_, client)| now.saturating_duration_since(client.drained_at) > deadline)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &stale {
            self.remove_client(id);
        }
        !stale.is_empty()
    }

    fn remove_client(&mut self, id: &str) {
        let Some(mut client) = self.clients.remove(id) else {
            return;
        };
        let mut released = Vec::new();
        client.shut(ErrorCode::Shutdown, &mut self.watched, &mut released);
        self.forget_unwatched(released);
    }

    fn mark_gap(&mut self, lane: Lane, reason: GapReason) {
        self.remove(&lane);
        self.remove_remote(&lane);
        if self.watched.contains_key(&lane) && self.topics.len() < MAX_KEYS {
            let mut entry = TopicState::new(
                Cursor {
                    epoch: epoch(),
                    seq: Seq(0),
                },
                None,
            );
            entry.gap_reason = Some(reason);
            self.topics.insert(lane, entry);
        }
    }

    fn release_waiting_snapshot(&mut self, lane: &Lane) -> bool {
        let Some(watch) = self.watched.get_mut(lane).filter(|watch| watch.waiting > 0) else {
            return false;
        };
        watch.waiting = 0;
        for client in self.clients.values_mut() {
            for sub in &mut client.subscriptions {
                if &sub.lane == lane {
                    sub.waiting_snapshot = false;
                }
            }
        }
        true
    }

    fn remove(&mut self, lane: &Lane) {
        if let Some(old) = self.topics.remove(lane) {
            self.replay_bytes -= old.replay_bytes;
            self.snapshot_bytes -= old.snapshot.map_or(0, |s| s.len());
        }
    }

    fn remove_remote(&mut self, lane: &Lane) -> Option<RemoteSnapshot> {
        let old = self.remote_snapshots.remove(lane)?;
        self.remote_bytes -= old.begin.byte_length;
        Some(old)
    }

    fn publish(
        &mut self,
        lane: Lane,
        snapshot: Payload,
        delta: Option<Payload>,
        force: bool,
    ) -> Result<(bool, bool), PublishError> {
        if !force
            && delta.is_none()
            && self
                .topics
                .get(&lane)
                .filter(|s| s.anchored())
                .and_then(|s| s.snapshot.as_ref())
                .is_some_and(|old| old.bytes() == snapshot.bytes())
        {
            return Ok((self.release_waiting_snapshot(&lane), false));
        }
        let cursor = self
            .topics
            .get(&lane)
            .and_then(|old| {
                old.cursor.seq.0.checked_add(1).map(|n| Cursor {
                    epoch: old.cursor.epoch.clone(),
                    seq: Seq(n),
                })
            })
            .unwrap_or_else(|| Cursor {
                epoch: epoch(),
                seq: Seq(0),
            });
        let record = match delta {
            Some(payload) => (DataType::Delta, payload),
            None => (DataType::Snapshot, snapshot.clone()),
        };
        self.set_snapshot(lane.clone(), cursor.clone(), snapshot)?;
        let broke = self.append(lane.clone(), cursor, record.0, record.1);
        self.release_waiting_snapshot(&lane);
        Ok((true, broke))
    }

    fn set_snapshot(
        &mut self,
        lane: Lane,
        cursor: Cursor,
        snapshot: Payload,
    ) -> Result<Update, PublishError> {
        let old_bytes = self
            .topics
            .get(&lane)
            .and_then(|s| s.snapshot.as_ref())
            .map_or(0, |s| s.len());
        if snapshot.len() > MAX_SNAPSHOT_BYTES
            || self.snapshot_bytes - old_bytes + snapshot.len() > GLOBAL_SNAPSHOT_BYTES
            || (!self.topics.contains_key(&lane) && self.topics.len() >= MAX_KEYS)
        {
            return Err(PublishError::Capacity);
        }
        if let Some(old) = self.topics.get_mut(&lane).filter(|old| {
            old.snapshot.is_some()
                && old.cursor.epoch == cursor.epoch
                && cursor.seq <= old.cursor.seq
        }) {
            // An equal or older cut of the same producer epoch never rewinds the lane; it can only
            // re-anchor it when the retained replay still bridges the new anchor to the cursor.
            if cursor.seq > old.snapshot_seq && old.can_resume(&cursor) {
                self.snapshot_bytes = self.snapshot_bytes - old_bytes + snapshot.len();
                self.replay_bytes += old.retire_snapshot();
                while old.replay_bytes > MAX_REPLAY_BYTES {
                    self.replay_bytes -= old.prune();
                }
                old.snapshot = Some(snapshot);
                old.snapshot_seq = cursor.seq;
                old.awaiting_remote_cut = false;
                old.gap_reason = None;
            }
            self.trim_global_replay();
            return Ok(Update::Kept);
        }
        if self.topics.get(&lane).is_some_and(|s| {
            s.cursor.epoch != cursor.epoch
                || (s.cursor != cursor && s.cursor.seq.0.checked_add(1) != Some(cursor.seq.0))
        }) {
            self.remove(&lane);
        }
        let entry = self
            .topics
            .entry(lane)
            .or_insert_with(|| TopicState::new(cursor.clone(), None));
        self.snapshot_bytes -= entry.snapshot.as_ref().map_or(0, |s| s.len());
        self.snapshot_bytes += snapshot.len();
        self.replay_bytes += entry.retire_snapshot();
        entry.snapshot = Some(snapshot);
        entry.audience = None;
        entry.snapshot_seq = cursor.seq;
        entry.cursor = cursor;
        entry.awaiting_remote_cut = false;
        entry.gap_reason = None;
        Ok(Update::Advanced)
    }

    fn append(&mut self, lane: Lane, cursor: Cursor, kind: DataType, payload: Payload) -> bool {
        let State {
            topics,
            replay_bytes,
            order,
            ..
        } = self;
        let entry = topics.get_mut(&lane).expect("snapshot precedes replay");
        let chunked_anchor = lane.1.topic == Topic::ChatThread
            && kind == DataType::Snapshot
            && entry.snapshot_seq == cursor.seq
            && !payload.fits_record();
        if latest_only(&lane.1) || (!chunked_anchor && !payload.fits_record()) {
            *replay_bytes -= entry.replay_bytes;
            entry.replay.clear();
            entry.replay_bytes = 0;
            entry.cursor = cursor;
            return false;
        }
        if entry
            .replay
            .back()
            .is_some_and(|back| back.seq == cursor.seq)
        {
            return false;
        }
        *order = order.wrapping_add(1);
        let bytes = FRAME_OVERHEAD + if chunked_anchor { 0 } else { payload.len() };
        *replay_bytes += bytes;
        entry.replay_bytes += bytes;
        entry.replay.push_back(Replay {
            order: *order,
            seq: cursor.seq,
            kind,
            payload,
            bytes,
        });
        entry.cursor = cursor;
        while entry.replay.len() > MAX_REPLAY_RECORDS || entry.replay_bytes > MAX_REPLAY_BYTES {
            *replay_bytes -= entry.prune();
        }
        self.trim_global_replay()
    }

    fn trim_global_replay(&mut self) -> bool {
        let mut broke = false;
        while self.replay_bytes > GLOBAL_REPLAY_BYTES {
            let Some((lane, oldest)) = self
                .topics
                .iter_mut()
                .filter(|(_, topic)| !topic.replay.is_empty())
                .min_by_key(|(_, topic)| topic.replay[0].order)
            else {
                break;
            };
            let anchored = oldest.anchored();
            self.replay_bytes -= oldest.prune();
            if anchored && !oldest.anchored() {
                oldest.awaiting_remote_cut |= lane.1.topic == Topic::ChatThread;
                broke |= self.watched.contains_key(lane);
            }
        }
        broke
    }

    fn pop(&mut self, id: &str, heartbeat_due: bool, now: Instant) -> Pop {
        let Some(client) = self.clients.get_mut(id) else {
            return Pop::End;
        };
        client.drained_at = now;
        if let Some(code) = client.closing {
            self.remove_client(id);
            return Pop::Ready(WireRecord::Control(ControlEnvelope::new(
                ControlRecord::Closing(Closing {
                    code,
                }),
            )));
        }
        if let Some(record) = client.control.pop_front() {
            return Pop::Ready(WireRecord::Control(ControlEnvelope::new(record)));
        }
        if let Some((key, code)) = client.errors.pop_first() {
            return Pop::Ready(WireRecord::Control(ControlEnvelope::new(
                ControlRecord::TopicError(TopicError {
                    topic: key.topic,
                    scope: key.scope,
                    code,
                    request_id: None,
                }),
            )));
        }
        if heartbeat_due {
            return Pop::Heartbeat;
        }
        let n = client.subscriptions.len();
        for _ in 0..n {
            let mut sub = client
                .subscriptions
                .pop_front()
                .expect("subscription ring length");
            if let Some(credits) = &mut sub.credits {
                credits.regrant(now);
            }
            let frame = sub.next(
                self.topics.get(&sub.lane),
                &self.absent_epoch,
                client.revision,
                now,
            );
            client.subscriptions.push_back(sub);
            if let Some(frame) = frame {
                return Pop::Frame(frame);
            }
        }
        Pop::Empty(
            client
                .subscriptions
                .iter()
                .filter_map(|sub| sub.credits.as_ref()?.deadline())
                .min(),
        )
    }
}

struct Outgoing {
    key: TopicKey,
    cursor: Cursor,
    kind: DataType,
    revision: u64,
    payload: OutgoingPayload,
}

enum OutgoingPayload {
    Json(Value),
    Blob(Payload),
    Chunk { bytes: Payload, index: usize },
}

fn chunk(bytes: &Blob, index: usize) -> SnapshotChunk {
    let start = index * CHUNK_BYTES;
    let end = (start + CHUNK_BYTES).min(bytes.len());
    SnapshotChunk {
        index,
        data: STANDARD.encode(&bytes.bytes()[start..end]),
    }
}

impl Outgoing {
    fn envelope<P>(&self, payload: P) -> DataEnvelope<P> {
        DataEnvelope {
            v: VERSION,
            topic: self.key.topic,
            scope: self.key.scope.clone(),
            epoch: self.cursor.epoch.clone(),
            seq: self.cursor.seq,
            subscription_revision: self.revision,
            data_type: self.kind,
            payload,
        }
    }

    fn into_line(self) -> Option<String> {
        match &self.payload {
            OutgoingPayload::Json(value) => serde_json::to_string(&self.envelope(value)),
            OutgoingPayload::Blob(blob) => serde_json::to_string(&self.envelope(&*blob.0)),
            OutgoingPayload::Chunk {
                bytes,
                index,
            } => serde_json::to_string(&self.envelope(chunk(bytes, *index))),
        }
        .ok()
    }

    #[cfg(any(test, feature = "test-support"))]
    fn into_wire(self) -> WireRecord {
        let payload = match &self.payload {
            OutgoingPayload::Json(value) => value.clone(),
            OutgoingPayload::Blob(blob) => {
                serde_json::from_str(blob.0.get()).expect("validated event bus payload")
            }
            OutgoingPayload::Chunk {
                bytes,
                index,
            } => json(chunk(bytes, *index)),
        };
        WireRecord::Data(self.envelope(payload))
    }
}

impl Subscription {
    fn set_credits(&mut self, limit: Option<u32>, now: Instant) {
        match (limit, &mut self.credits) {
            (Some(limit), Some(credits)) => credits.limit = limit as usize,
            (limit, credits) => *credits = limit.map(|limit| Credits::new(limit, now)),
        }
    }

    fn out_of_credit(&self) -> bool {
        self.credits.as_ref().is_some_and(Credits::exhausted)
    }

    fn take_credit(&mut self, seq: Seq, now: Instant) {
        if let Some(credits) = &mut self.credits {
            credits.sent.push_back((seq, now));
        }
    }

    fn drop_chunk(&mut self) {
        if let (Some(chunk), Some(credits)) = (self.chunk.take(), &mut self.credits) {
            credits.cancel(chunk.cursor.seq);
        }
    }

    fn next(
        &mut self,
        state: Option<&TopicState>,
        absent_epoch: &str,
        revision: u64,
        now: Instant,
    ) -> Option<Outgoing> {
        if self.waiting_snapshot {
            return None;
        }
        let key = self.lane.1.clone();
        let out = |cursor, kind, payload| Outgoing {
            key,
            cursor,
            kind,
            revision,
            payload,
        };
        let absent = Cursor {
            epoch: absent_epoch.to_owned(),
            seq: Seq(0),
        };
        let current = state.map_or(&absent, |s| &s.cursor);
        // Withdrawing a frame is not a replay gap: the target may already be gone.
        if self.lane.1.topic == Topic::BrowserFrame
            && state.is_none_or(|s| s.snapshot.is_none() && s.gap_reason.is_none())
        {
            self.cursor = None;
        }
        if let Some(cursor) = &self.cursor {
            if cursor == current && self.chunk.is_none() {
                return None;
            }
            let skip_to_latest = latest_only(&self.lane.1)
                && cursor.epoch == current.epoch
                && cursor.seq < current.seq
                && state.is_some_and(|s| s.snapshot.is_some() && s.snapshot_seq == current.seq);
            // A reader directly before a chunked cut can consume it without a replay gap.
            // Older readers whose missing deltas were evicted still get a lane-local gap.
            let next_is_chunked_cut = state.is_some_and(|state| {
                cursor.epoch == current.epoch
                    && cursor.seq.0.checked_add(1) == Some(state.snapshot_seq.0)
                    && state.anchored()
                    && state
                        .snapshot
                        .as_ref()
                        .is_some_and(|snapshot| !snapshot.fits_record())
            });
            if let Some(state) = state.filter(|s| !skip_to_latest && s.can_resume(cursor)) {
                if cursor != current {
                    let next = Seq(cursor.seq.0 + 1);
                    let index = state.replay.len() - (current.seq.0 - cursor.seq.0) as usize;
                    let record = state.replay.get(index)?;
                    if record.seq == next {
                        let cursor = Cursor {
                            epoch: current.epoch.clone(),
                            seq: next,
                        };
                        if !record.payload.fits_record() {
                            return self.next_chunk(&record.payload, cursor, revision, now);
                        }
                        self.drop_chunk();
                        if self.out_of_credit() {
                            return None;
                        }
                        self.take_credit(next, now);
                        self.cursor = Some(cursor.clone());
                        return Some(out(
                            cursor,
                            record.kind,
                            OutgoingPayload::Blob(record.payload.clone()),
                        ));
                    }
                }
            } else if !skip_to_latest
                && !next_is_chunked_cut
                && (self.chunk.is_none() || self.lane.1.topic == Topic::ChatThread)
                && self.gap_for.as_ref() != Some(current)
            {
                let reason =
                    state
                        .and_then(|s| s.gap_reason)
                        .unwrap_or(if cursor.epoch == current.epoch {
                            GapReason::ReplayExpired
                        } else {
                            GapReason::EpochChanged
                        });
                self.gap_for = Some(current.clone());
                // Recovery follows automatically; the client may still explicitly reset this key.
                self.drop_chunk();
                self.cursor = None;
                return Some(out(
                    current.clone(),
                    DataType::Gap,
                    OutgoingPayload::Json(json(GapPayload {
                        reason,
                    })),
                ));
            }
        }
        let Some((state, snapshot)) =
            state.and_then(|s| s.snapshot.as_ref().map(|snapshot| (s, snapshot)))
        else {
            self.drop_chunk();
            if self.unavailable_for.as_ref() == Some(current) {
                return None;
            }
            self.unavailable_for = Some(current.clone());
            self.cursor = None;
            return Some(out(
                current.clone(),
                DataType::Unavailable,
                OutgoingPayload::Json(json(UnavailablePayload {
                    code: ErrorCode::Unavailable,
                })),
            ));
        };
        let anchor = Cursor {
            epoch: current.epoch.clone(),
            seq: state.snapshot_seq,
        };
        if anchor != *current && !state.can_resume(&anchor) {
            if self.unavailable_for.as_ref() == Some(current) {
                return None;
            }
            self.unavailable_for = Some(current.clone());
            self.cursor = None;
            self.drop_chunk();
            return Some(out(
                current.clone(),
                DataType::Unavailable,
                OutgoingPayload::Json(json(UnavailablePayload {
                    code: ErrorCode::Unavailable,
                })),
            ));
        }
        if snapshot.fits_record() {
            self.drop_chunk();
            if self.out_of_credit() {
                return None;
            }
            self.take_credit(anchor.seq, now);
            self.unavailable_for = None;
            self.cursor = Some(anchor.clone());
            return Some(out(
                anchor,
                DataType::Snapshot,
                OutgoingPayload::Blob(snapshot.clone()),
            ));
        }
        self.next_chunk(snapshot, anchor, revision, now)
    }

    fn next_chunk(
        &mut self,
        snapshot: &Payload,
        anchor: Cursor,
        revision: u64,
        now: Instant,
    ) -> Option<Outgoing> {
        let key = self.lane.1.clone();
        let out = |cursor, kind, payload| Outgoing {
            key,
            cursor,
            kind,
            revision,
            payload,
        };
        let count = snapshot.len().div_ceil(CHUNK_BYTES);
        match &mut self.chunk {
            Some(chunk) if chunk.cursor == anchor && chunk.next < count => {
                let index = chunk.next;
                chunk.next += 1;
                Some(out(
                    anchor,
                    DataType::SnapshotChunk,
                    OutgoingPayload::Chunk {
                        bytes: snapshot.clone(),
                        index,
                    },
                ))
            }
            Some(chunk) if chunk.cursor == anchor => {
                self.unavailable_for = None;
                self.chunk = None;
                self.cursor = Some(anchor.clone());
                Some(out(
                    anchor,
                    DataType::SnapshotEnd,
                    OutgoingPayload::Json(json(SnapshotEnd {
                        chunk_count: count,
                    })),
                ))
            }
            _ => {
                self.drop_chunk();
                if self.out_of_credit() {
                    return None;
                }
                self.take_credit(anchor.seq, now);
                self.chunk = Some(ChunkPosition {
                    cursor: anchor.clone(),
                    next: 0,
                });
                Some(out(
                    anchor,
                    DataType::SnapshotBegin,
                    OutgoingPayload::Json(json(SnapshotBegin {
                        encoding: SnapshotEncoding::Base64Json,
                        byte_length: snapshot.len(),
                        chunk_count: count,
                    })),
                ))
            }
        }
    }
}

enum Pop {
    Ready(WireRecord),
    Frame(Outgoing),
    Heartbeat,
    Empty(Option<Instant>),
    End,
}

enum Item {
    Record(WireRecord),
    Frame(Outgoing),
}

impl Connection {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn shutdown_receiver(&self) -> watch::Receiver<bool> {
        self.hub.shutdown_receiver()
    }

    pub async fn next_line_with_cursor(&mut self) -> Option<(String, Option<(TopicKey, Cursor)>)> {
        match self.next_item().await? {
            Item::Record(record) => Some((serde_json::to_string(&record).ok()?, None)),
            Item::Frame(frame) => {
                let meta = (frame.key.clone(), frame.cursor.clone());
                Some((frame.into_line()?, Some(meta)))
            }
        }
    }

    pub async fn next_line(&mut self) -> Option<String> {
        match self.next_item().await? {
            Item::Record(record) => serde_json::to_string(&record).ok(),
            Item::Frame(frame) => frame.into_line(),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn next(&mut self) -> Option<WireRecord> {
        Some(match self.next_item().await? {
            Item::Record(record) => record,
            Item::Frame(frame) => frame.into_wire(),
        })
    }

    async fn next_item(&mut self) -> Option<Item> {
        loop {
            self.changes.borrow_and_update();
            let now = Instant::now();
            let frame = self
                .hub
                .state
                .lock()
                .pop(&self.id, now >= self.heartbeat_deadline, now);
            match frame {
                Pop::Ready(record) => return Some(Item::Record(record)),
                Pop::Frame(frame) => {
                    if self
                        .hub
                        .delivery_guards
                        .read()
                        .iter()
                        .all(|guard| guard(&frame.key))
                    {
                        return Some(Item::Frame(frame));
                    }
                    self.hub.deny(&self.id, &frame.key, ErrorCode::Unauthorized);
                }
                Pop::End => return None,
                Pop::Heartbeat => {
                    self.heartbeat.tick().await;
                    return Some(Item::Record(self.next_heartbeat()));
                }
                Pop::Empty(regrant) => tokio::select! {
                    _ = self.heartbeat.tick() => return Some(Item::Record(self.next_heartbeat())),
                    result = self.changes.changed() => if result.is_err() { return None; },
                    _ = tokio::time::sleep_until(regrant.unwrap_or(now)), if regrant.is_some() => {},
                },
            }
        }
    }

    fn next_heartbeat(&mut self) -> WireRecord {
        self.heartbeat_deadline = Instant::now() + Duration::from_millis(HEARTBEAT_INTERVAL_MS);
        WireRecord::Control(ControlEnvelope::new(ControlRecord::Heartbeat(Heartbeat {})))
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.hub.write().remove_client(&self.id);
        wake(&self.hub.interests);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn key(project: &str, topic: Topic) -> TopicKey {
        TopicKey {
            topic,
            scope: Scope::project(project),
        }
    }

    fn principal(name: &str) -> Principal {
        Principal::new(name.into())
    }

    async fn open(hub: &Arc<Hub>, p: &Principal) -> (Connection, String) {
        let mut conn = hub
            .open(
                p.clone(),
                Identity::Worker {
                    instance_id: "worker".into(),
                    project_id: "project".into(),
                },
            )
            .unwrap();
        let WireRecord::Control(ControlEnvelope {
            record: ControlRecord::Hello(hello),
            ..
        }) = conn.next().await.unwrap()
        else {
            panic!("hello first");
        };
        (conn, hello.connection_id)
    }

    fn req(id: &str, n: u64, subscriptions: Vec<(TopicKey, Option<Cursor>)>) -> ControlRequest {
        ControlRequest {
            connection_id: id.into(),
            request_id: n,
            replace: Some(
                subscriptions
                    .into_iter()
                    .map(|(k, cursor)| Interest {
                        topic: k.topic,
                        scope: k.scope,
                        cursor,
                        credits: None,
                    })
                    .collect(),
            ),
            reset: None,
        }
    }

    async fn ack(conn: &mut Connection, revision: u64) {
        let WireRecord::Control(ControlEnvelope {
            record: ControlRecord::SubscriptionAck(ack),
            ..
        }) = conn.next().await.unwrap()
        else {
            panic!("ack required");
        };
        assert_eq!(ack.subscription_revision, revision);
    }

    async fn next(conn: &mut Connection) -> DataEnvelope {
        let WireRecord::Data(frame) = conn.next().await.unwrap() else {
            panic!("data record required");
        };
        frame
    }

    #[tokio::test]
    async fn contiguous_resume_then_per_key_gap_and_new_epoch() {
        let hub = Arc::new(Hub::new());
        let topic = key("project", Topic::WorkspaceRoots);
        let other = key("project", Topic::CatalogCaps);
        let client = principal("client");
        hub.replace(Partition::Project, topic.clone(), &json!(0))
            .unwrap();
        let at_zero = hub.cursor(&Partition::Project, &topic).unwrap();
        for n in 1..=2 {
            hub.publish(
                Partition::Project,
                topic.clone(),
                &json!(n),
                Some(&json!({"delta": n})),
            )
            .unwrap();
        }
        let (mut conn, id) = open(&hub, &client).await;
        hub.commit(
            &client,
            req(&id, 1, vec![(topic.clone(), Some(at_zero.clone()))]),
            |_| Ok(Partition::Project),
        )
        .unwrap();
        ack(&mut conn, 1).await;
        for seq in 1..=2 {
            let data = next(&mut conn).await;
            assert_eq!(
                (data.seq, data.data_type, data.payload),
                (Seq(seq), DataType::Delta, json!({"delta": seq}))
            );
        }
        for n in 3..=(MAX_REPLAY_RECORDS + 3) {
            hub.replace(Partition::Project, topic.clone(), &n).unwrap();
        }
        hub.replace(Partition::Project, other.clone(), &json!("other"))
            .unwrap();
        hub.commit(
            &client,
            req(
                &id,
                2,
                vec![(topic.clone(), Some(at_zero.clone())), (other, None)],
            ),
            |_| Ok(Partition::Project),
        )
        .unwrap();
        ack(&mut conn, 2).await;
        assert_eq!(next(&mut conn).await.data_type, DataType::Gap);
        assert_eq!(next(&mut conn).await.payload, "other");
        let snapshot = next(&mut conn).await;
        assert_eq!(snapshot.data_type, DataType::Snapshot);
        assert_eq!(snapshot.payload, MAX_REPLAY_RECORDS + 3);
        hub.reset(Partition::Project, topic.clone(), &json!({"new": true}))
            .unwrap();
        let gap = next(&mut conn).await;
        assert_eq!(gap.payload["reason"], "epoch_changed");
        assert_ne!(gap.epoch, snapshot.epoch);
        assert_eq!(next(&mut conn).await.payload, json!({"new": true}));
    }

    #[tokio::test]
    async fn large_snapshot_is_atomic_and_does_not_starve_a_small_topic_or_consumer() {
        let hub = Arc::new(Hub::new());
        let a = key("project", Topic::CatalogCaps);
        let b = key("project", Topic::CatalogModes);
        let payload = "🦎".repeat(CHUNK_BYTES);
        hub.replace(Partition::Project, a.clone(), &payload)
            .unwrap();
        let p = principal("slow");
        let (mut slow, slow_id) = open(&hub, &p).await;
        hub.commit(
            &p,
            req(&slow_id, 1, vec![(a.clone(), None), (b.clone(), None)]),
            |_| Ok(Partition::Project),
        )
        .unwrap();
        ack(&mut slow, 1).await;
        let begin = next(&mut slow).await;
        assert_eq!(begin.data_type, DataType::SnapshotBegin);
        hub.replace(Partition::Project, b.clone(), &true).unwrap();
        let fast_p = principal("fast");
        let (mut fast, fast_id) = open(&hub, &fast_p).await;
        hub.commit(&fast_p, req(&fast_id, 1, vec![(b, None)]), |_| {
            Ok(Partition::Project)
        })
        .unwrap();
        ack(&mut fast, 1).await;
        assert_eq!(next(&mut fast).await.payload, true);
        let concurrent = next(&mut slow).await;
        assert_eq!(concurrent.payload, true);
        let mut reassembled = Vec::new();
        loop {
            let frame = next(&mut slow).await;
            assert_eq!(frame.seq, begin.seq);
            assert_eq!(frame.epoch, begin.epoch);
            if frame.data_type == DataType::SnapshotEnd {
                break;
            }
            let chunk: SnapshotChunk = serde_json::from_value(frame.payload).unwrap();
            assert_eq!(chunk.index, reassembled.len().div_ceil(CHUNK_BYTES));
            reassembled.extend_from_slice(&STANDARD.decode(chunk.data).unwrap());
        }
        assert_eq!(
            serde_json::from_slice::<String>(&reassembled).unwrap(),
            payload
        );
        assert!(hub.state.lock().replay_bytes <= GLOBAL_REPLAY_BYTES);
        assert!(hub.state.lock().clients[&slow_id].control.len() < MAX_CONTROL_QUEUE);
    }

    #[tokio::test]
    async fn upstream_gap_then_same_cursor_snapshot_recovers() {
        let hub = Arc::new(Hub::new());
        let topic = key("project", Topic::WorkspaceRoots);
        let p = principal("viewer");
        let (mut conn, id) = open(&hub, &p).await;
        hub.commit(&p, req(&id, 1, vec![(topic.clone(), None)]), |_| {
            Ok(Partition::Project)
        })
        .unwrap();
        ack(&mut conn, 1).await;
        assert_eq!(next(&mut conn).await.data_type, DataType::Unavailable);
        let remote = |kind, payload| DataEnvelope {
            v: VERSION,
            topic: topic.topic,
            scope: topic.scope.clone(),
            epoch: "upstream".into(),
            seq: Seq(9),
            subscription_revision: 1,
            data_type: kind,
            payload,
        };
        hub.ingest(
            Partition::Project,
            remote(DataType::Gap, json!({"reason":"source_lag"})),
        )
        .unwrap();
        assert_eq!(next(&mut conn).await.data_type, DataType::Unavailable);
        hub.ingest(
            Partition::Project,
            remote(DataType::Snapshot, json!({"new":"upstream-snapshot"})),
        )
        .unwrap();
        let snapshot = next(&mut conn).await;
        assert_eq!(snapshot.seq, Seq(9));
        assert_eq!(snapshot.payload["new"], "upstream-snapshot");
    }

    #[tokio::test]
    async fn remote_object_fence_blocks_even_a_valid_cached_cursor() {
        let hub = Arc::new(Hub::new());
        let topic = key("project", Topic::ChatThread);
        hub.replace(Partition::Project, topic.clone(), &json!("old scope"))
            .unwrap();
        let prior = hub.cursor(&Partition::Project, &topic).unwrap();
        hub.replace(Partition::Project, topic.clone(), &json!("cached secret"))
            .unwrap();
        let p = principal("viewer");
        let (mut conn, id) = open(&hub, &p).await;
        hub.commit_with_fresh_snapshots(
            &p,
            req(&id, 1, vec![(topic.clone(), Some(prior))]),
            |_| Ok(Partition::Project),
            |_| true,
        )
        .unwrap();
        ack(&mut conn, 1).await;
        assert!(futures::poll!(std::pin::pin!(conn.next())).is_pending());
        hub.invalidate(Partition::Project, topic.clone(), GapReason::SourceLag);
        hub.finish_remote_checkpoint(&Partition::Project, &topic);
        assert_eq!(next(&mut conn).await.data_type, DataType::Unavailable);
    }

    #[tokio::test]
    async fn new_chat_interest_waits_for_fresh_producer_cut() {
        let hub = Arc::new(Hub::new());
        let chat = key("project", Topic::ChatThread);
        hub.replace(Partition::Project, chat.clone(), &json!({"old": true}))
            .unwrap();
        let p = principal("viewer");
        let (mut conn, id) = open(&hub, &p).await;
        hub.commit_with_fresh_snapshots(
            &p,
            req(&id, 1, vec![(chat.clone(), None)]),
            |_| Ok(Partition::Project),
            |_| true,
        )
        .unwrap();
        ack(&mut conn, 1).await;
        assert!(hub.needs_checkpoint(&Partition::Project, &chat));
        assert!(futures::poll!(std::pin::pin!(conn.next())).is_pending());
        hub.checkpoint(Partition::Project, chat.clone(), &json!({"fresh": true}))
            .unwrap();
        assert!(!hub.needs_checkpoint(&Partition::Project, &chat));
        assert_eq!(next(&mut conn).await.payload, json!({"fresh": true}));
    }

    #[tokio::test(start_paused = true)]
    async fn one_idle_connection_has_heartbeats_and_no_implicit_interests() {
        let hub = Arc::new(Hub::new());
        let (mut conn, _) = open(&hub, &principal("viewer")).await;
        assert!(hub.interests().is_empty());
        for n in 1..=3 {
            let start = Instant::now();
            let WireRecord::Control(ControlEnvelope {
                record: ControlRecord::Heartbeat(_),
                ..
            }) = conn.next().await.unwrap()
            else {
                panic!("only heartbeat without interests");
            };
            assert_eq!(
                start.elapsed(),
                Duration::from_millis(HEARTBEAT_INTERVAL_MS)
            );
            assert_eq!(hub.state.lock().clients.len(), 1);
            assert!(
                hub.state.lock().topics.is_empty(),
                "heartbeat {n} cannot hydrate any topic"
            );
        }
    }

    #[tokio::test]
    async fn latest_only_frames_skip_to_the_newest_snapshot_without_replay_or_gap() {
        let hub = Arc::new(Hub::new());
        let frame = TopicKey {
            topic: Topic::BrowserFrame,
            scope: Scope::Project {
                project_id: "project".into(),
                chat_id: None,
                resource_id: Some("tab".into()),
                variant: None,
            },
        };
        hub.replace(Partition::Project, frame.clone(), &json!({"n": 0}))
            .unwrap();
        let p = principal("viewer");
        let (mut conn, id) = open(&hub, &p).await;
        hub.commit(&p, req(&id, 1, vec![(frame.clone(), None)]), |_| {
            Ok(Partition::Project)
        })
        .unwrap();
        ack(&mut conn, 1).await;
        let first = next(&mut conn).await;
        assert_eq!(
            (first.data_type, first.payload.clone()),
            (DataType::Snapshot, json!({"n": 0}))
        );
        for n in 1..=5 {
            hub.replace(Partition::Project, frame.clone(), &json!({"n": n}))
                .unwrap();
        }
        assert!(hub
            .state
            .lock()
            .topics
            .values()
            .all(|topic| topic.replay.is_empty()));
        let latest = next(&mut conn).await;
        assert_eq!(
            (latest.data_type, latest.seq, latest.payload, latest.epoch),
            (
                DataType::Snapshot,
                Seq(5),
                json!({"n": 5}),
                first.epoch.clone()
            )
        );
        let large = "x".repeat(CHUNK_BYTES * 2);
        hub.replace(
            Partition::Project,
            frame.clone(),
            &json!({"n": 6, "data": large}),
        )
        .unwrap();
        let begin = next(&mut conn).await;
        assert_eq!(
            (begin.data_type, begin.seq),
            (DataType::SnapshotBegin, Seq(6))
        );
        let mut reassembled = Vec::new();
        loop {
            let part = next(&mut conn).await;
            assert_eq!(part.seq, Seq(6));
            if part.data_type == DataType::SnapshotEnd {
                break;
            }
            let chunk: SnapshotChunk = serde_json::from_value(part.payload).unwrap();
            reassembled.extend_from_slice(&STANDARD.decode(chunk.data).unwrap());
        }
        assert_eq!(
            serde_json::from_slice::<Value>(&reassembled).unwrap()["n"],
            json!(6)
        );
        hub.replace(Partition::Project, frame.clone(), &json!({"n": 7}))
            .unwrap();
        let after = next(&mut conn).await;
        assert_eq!(
            (after.data_type, after.seq, after.payload),
            (DataType::Snapshot, Seq(7), json!({"n": 7}))
        );
        hub.invalidate(Partition::Project, frame, GapReason::SourceLag);
        let loss = next(&mut conn).await;
        assert_eq!(loss.data_type, DataType::Gap);
        assert_eq!(
            serde_json::from_value::<GapPayload>(loss.payload)
                .unwrap()
                .reason,
            GapReason::SourceLag
        );
    }

    #[tokio::test]
    async fn collaboration_invalidations_keep_no_replay_and_never_resume_an_old_lane() {
        let hub = Arc::new(Hub::new());
        let lane = TopicKey {
            topic: Topic::ChatCollaboration,
            scope: Scope::Project {
                project_id: "project".into(),
                chat_id: Some("chat".into()),
                resource_id: None,
                variant: None,
            },
        };
        hub.reset(
            Partition::Project,
            lane.clone(),
            &json!({"revision": null, "presence": 0}),
        )
        .unwrap();
        let p = principal("viewer");
        let (mut conn, id) = open(&hub, &p).await;
        hub.commit(&p, req(&id, 1, vec![(lane.clone(), None)]), |_| {
            Ok(Partition::Project)
        })
        .unwrap();
        ack(&mut conn, 1).await;
        let first = next(&mut conn).await;
        assert_eq!(first.data_type, DataType::Snapshot);
        for revision in 1..=4 {
            hub.replace(
                Partition::Project,
                lane.clone(),
                &json!({"revision": revision, "presence": 0}),
            )
            .unwrap();
        }
        assert!(hub
            .state
            .lock()
            .topics
            .values()
            .all(|topic| topic.replay.is_empty()));
        let latest = next(&mut conn).await;
        assert_eq!(
            (latest.data_type, latest.seq, latest.payload.clone()),
            (
                DataType::Snapshot,
                Seq(4),
                json!({"revision": 4, "presence": 0})
            )
        );
        // A reader resuming the forgotten lane's cursor gets a fresh cut, not that lane's history.
        let old = Cursor {
            epoch: latest.epoch.clone(),
            seq: latest.seq,
        };
        hub.forget(Partition::Project, &lane);
        hub.reset(
            Partition::Project,
            lane.clone(),
            &json!({"revision": 4, "presence": 0}),
        )
        .unwrap();
        let q = principal("reconnected");
        let (mut again, again_id) = open(&hub, &q).await;
        hub.commit(
            &q,
            req(&again_id, 1, vec![(lane.clone(), Some(old))]),
            |_| Ok(Partition::Project),
        )
        .unwrap();
        ack(&mut again, 1).await;
        let resumed = next(&mut again).await;
        assert_eq!(resumed.data_type, DataType::Gap);
        let fresh = next(&mut again).await;
        assert_eq!(fresh.data_type, DataType::Snapshot);
        assert_ne!(fresh.epoch, latest.epoch);
    }

    #[tokio::test]
    async fn atomic_authorization_and_scoped_replay_do_not_leak_between_clients() {
        let hub = Arc::new(Hub::new());
        let secret = key("p1", Topic::ChatThread);
        let different_project = key("p2", Topic::ChatThread);
        let different_topic = key("p1", Topic::ChatSettings);
        let owner = principal("owner");
        let outsider = principal("outsider");
        let owner_part = Partition::Principal("owner".to_owned());
        hub.replace(owner_part.clone(), secret.clone(), &json!("secret"))
            .unwrap();
        let cursor = hub.cursor(&owner_part, &secret).unwrap();
        let (mut conn, id) = open(&hub, &outsider).await;
        assert_eq!(
            hub.commit(&owner, req(&id, 1, vec![(secret.clone(), None)]), |_| Ok(
                owner_part.clone()
            )),
            Err(ErrorCode::NotFound)
        );
        let forbidden = req(
            &id,
            1,
            vec![
                (secret.clone(), Some(cursor.clone())),
                (different_project.clone(), None),
            ],
        );
        assert_eq!(
            hub.commit(&outsider, forbidden, |k| if *k == different_project {
                Err(ErrorCode::Unauthorized)
            } else {
                Ok(Partition::Principal("outsider".into()))
            }),
            Err(ErrorCode::Unauthorized)
        );
        assert!(hub.interests().is_empty());
        let WireRecord::Control(ControlEnvelope {
            record: ControlRecord::TopicError(error),
            ..
        }) = conn.next().await.unwrap()
        else {
            panic!("typed scope refusal");
        };
        assert_eq!(error.code, ErrorCode::Unauthorized);
        let valid = req(
            &id,
            2,
            vec![
                (different_topic.clone(), Some(cursor.clone())),
                (secret.clone(), Some(cursor)),
            ],
        );
        let granted = hub
            .commit(&outsider, valid.clone(), |_| {
                Ok(Partition::Principal("outsider".into()))
            })
            .unwrap();
        assert_eq!(
            hub.commit(&outsider, valid, |_| panic!("duplicate should not reapply"))
                .unwrap(),
            granted
        );
        ack(&mut conn, 1).await;
        for _ in 0..4 {
            assert_ne!(next(&mut conn).await.payload, "secret");
        }
        hub.revoke_key(&secret);
        let WireRecord::Control(ControlEnvelope {
            record: ControlRecord::TopicError(error),
            ..
        }) = conn.next().await.unwrap()
        else {
            panic!("revoke must report the key before data");
        };
        assert_eq!(
            (error.topic, error.scope, error.code, error.request_id),
            (secret.topic, secret.scope.clone(), ErrorCode::Revoked, None)
        );
        assert!(hub.cursor(&owner_part, &secret).is_none());
        let outsider_part = Partition::Principal("outsider".into());
        for n in 0..2 {
            hub.replace(
                outsider_part.clone(),
                different_topic.clone(),
                &json!({"n": n}),
            )
            .unwrap();
            let frame = next(&mut conn).await;
            assert_eq!(
                (frame.topic, frame.payload),
                (different_topic.topic, json!({"n": n}))
            );
        }
        hub.replace(
            outsider_part.clone(),
            secret.clone(),
            &json!("after revoke"),
        )
        .unwrap();
        assert!(futures::poll!(std::pin::pin!(conn.next())).is_pending());
        assert_index(&hub);
    }

    fn chat(project: &str, topic: Topic, chat_id: &str) -> TopicKey {
        TopicKey {
            topic,
            scope: Scope::Project {
                project_id: project.into(),
                chat_id: Some(chat_id.into()),
                resource_id: None,
                variant: None,
            },
        }
    }

    fn object(key: &TopicKey) -> bool {
        matches!(
            &key.scope,
            Scope::Project {
                chat_id: Some(_),
                ..
            }
        )
    }

    fn assert_index(hub: &Hub) {
        let state = hub.state.lock();
        let mut expected: BTreeMap<Lane, (usize, usize)> = BTreeMap::new();
        for client in state.clients.values() {
            if client.closing.is_some() {
                assert!(client.subscriptions.is_empty());
                continue;
            }
            for sub in &client.subscriptions {
                let entry = expected.entry(sub.lane.clone()).or_default();
                entry.0 += 1;
                entry.1 += usize::from(sub.waiting_snapshot);
            }
        }
        let actual: BTreeMap<Lane, (usize, usize)> = state
            .watched
            .iter()
            .map(|(lane, watch)| (lane.clone(), (watch.subscribers, watch.waiting)))
            .collect();
        assert_eq!(actual, expected);
    }

    async fn control(conn: &mut Connection) -> ControlRecord {
        let WireRecord::Control(ControlEnvelope {
            record, ..
        }) = conn.next().await.unwrap()
        else {
            panic!("control record required");
        };
        record
    }

    #[tokio::test]
    async fn revocation_is_per_connection_and_an_identical_control_must_reauthorize() {
        let hub = Arc::new(Hub::new());
        let shared = chat("project", Topic::ChatThread, "shared");
        let alice = principal("first-session");
        let bob = principal("another-session");
        let (mut first, id) = open(&hub, &alice).await;
        let (mut other, other_id) = open(&hub, &bob).await;
        assert_eq!(first.id(), id);
        let initial = req(&id, 7, vec![(shared.clone(), None)]);
        hub.commit(&alice, initial.clone(), |_| Ok(Partition::Project))
            .unwrap();
        hub.commit(
            &bob,
            req(&other_id, 1, vec![(shared.clone(), None)]),
            |_| Ok(Partition::Project),
        )
        .unwrap();
        ack(&mut first, 1).await;
        ack(&mut other, 1).await;
        hub.replace(Partition::Project, shared.clone(), &json!("unread"))
            .unwrap();
        hub.revoke_connection_key(&id, &shared);
        let ControlRecord::TopicError(error) = control(&mut first).await else {
            panic!("key refusal")
        };
        assert_eq!(
            (error.scope, error.code, error.request_id),
            (shared.scope.clone(), ErrorCode::Revoked, None)
        );
        assert_eq!(next(&mut other).await.payload, json!("unread"));
        assert_eq!(
            hub.commit(&alice, initial.clone(), |_| Err(ErrorCode::Unauthorized)),
            Err(ErrorCode::Unauthorized)
        );
        assert_eq!(
            hub.commit(&alice, req(&id, 6, vec![]), |_| Ok(Partition::Project)),
            Err(ErrorCode::StaleRequest)
        );
        assert!(hub.current_keys(&id).is_empty());
        assert!(hub.current_keys(&other_id).contains(&shared));
        hub.revoke_connection(&other_id);
        assert_eq!(
            control(&mut other).await,
            ControlRecord::Closing(Closing {
                code: ErrorCode::Revoked
            })
        );
        assert!(other.next().await.is_none());
        assert_index(&hub);
    }

    #[tokio::test]
    async fn scoped_lists_never_resume_through_a_superseded_snapshot_or_delta() {
        let hub = Arc::new(Hub::new());
        let viewer = principal("viewer");
        let (mut conn, id) = open(&hub, &viewer).await;
        let key = TopicKey {
            topic: Topic::TasksList,
            scope: Scope::Project {
                project_id: "project".into(),
                chat_id: None,
                resource_id: Some("viewer".into()),
                variant: None,
            },
        };
        let partition = Partition::Project;
        hub.commit(&viewer, req(&id, 1, vec![(key.clone(), None)]), |_| {
            Ok(partition.clone())
        })
        .unwrap();
        ack(&mut conn, 1).await;
        hub.replace(partition.clone(), key.clone(), &json!([]))
            .unwrap();
        let mut remote = next(&mut conn).await;
        remote.data_type = DataType::Delta;
        remote.seq = Seq(1);
        assert!(matches!(
            hub.ingest(partition.clone(), remote),
            Err(PublishError::InvalidRemoteRecord)
        ));
        assert!(hub
            .publish_delta(partition.clone(), key.clone(), &json!("secret"))
            .is_err());
        hub.replace(partition.clone(), key.clone(), &json!(["removed"]))
            .unwrap();
        hub.replace(partition.clone(), key.clone(), &json!(["visible"]))
            .unwrap();
        let frame = next(&mut conn).await;
        assert_eq!(
            (frame.data_type, frame.seq, frame.payload),
            (DataType::Snapshot, Seq(2), json!(["visible"]))
        );
        drop(conn);
        assert!(hub.cursor(&partition, &key).is_none());
    }

    #[tokio::test]
    async fn revoking_one_chat_keeps_the_connection_and_the_other_chat_streaming() {
        let hub = Arc::new(Hub::new());
        let a = chat("project", Topic::ChatThread, "a");
        let b = chat("project", Topic::ChatThread, "b");
        for key in [&a, &b] {
            hub.replace(Partition::Project, key.clone(), &json!({"seq": 0}))
                .unwrap();
        }
        let p = principal("viewer");
        let (mut conn, id) = open(&hub, &p).await;
        hub.commit(
            &p,
            req(&id, 1, vec![(a.clone(), None), (b.clone(), None)]),
            |_| Ok(Partition::Project),
        )
        .unwrap();
        ack(&mut conn, 1).await;
        for _ in 0..2 {
            assert_eq!(next(&mut conn).await.data_type, DataType::Snapshot);
        }
        hub.publish_delta(Partition::Project, a.clone(), &json!({"a": 1}))
            .unwrap();
        assert_eq!(next(&mut conn).await.payload, json!({"a": 1}));
        hub.revoke_key(&a);
        let ControlRecord::TopicError(error) = control(&mut conn).await else {
            panic!("key-scoped error expected");
        };
        assert_eq!(
            (error.scope, error.code),
            (a.scope.clone(), ErrorCode::Revoked)
        );
        assert_eq!(hub.interests(), vec![(Partition::Project, b.clone())]);
        assert!(
            hub.cursor(&Partition::Project, &a).is_none(),
            "revoked replay is fenced"
        );
        for n in 1..=3 {
            hub.publish_delta(Partition::Project, b.clone(), &json!({"b": n}))
                .unwrap();
            let frame = next(&mut conn).await;
            assert_eq!(
                (frame.scope, frame.seq, frame.payload),
                (b.scope.clone(), Seq(n), json!({"b": n}))
            );
        }
        assert!(hub.state.lock().clients[&id].closing.is_none());
        assert_index(&hub);
    }

    #[tokio::test]
    async fn adding_a_key_does_not_resnapshot_continuing_chat_lanes() {
        let hub = Arc::new(Hub::new());
        let a = chat("project", Topic::ChatThread, "a");
        let b = chat("project", Topic::ChatThread, "b");
        let p = principal("viewer");
        let (mut conn, id) = open(&hub, &p).await;
        hub.commit_with_fresh_snapshots(
            &p,
            req(&id, 1, vec![(a.clone(), None)]),
            |_| Ok(Partition::Project),
            object,
        )
        .unwrap();
        ack(&mut conn, 1).await;
        assert!(hub.needs_checkpoint(&Partition::Project, &a));
        hub.checkpoint(Partition::Project, a.clone(), &json!({"cut": 0}))
            .unwrap();
        let snapshot = next(&mut conn).await;
        assert_eq!(snapshot.data_type, DataType::Snapshot);
        hub.publish_delta(Partition::Project, a.clone(), &json!({"streaming": 1}))
            .unwrap();
        assert_eq!(next(&mut conn).await.payload, json!({"streaming": 1}));
        let at = hub.cursor(&Partition::Project, &a).unwrap();
        let stale_cursor = Some(snapshot_cursor(&snapshot));
        hub.commit_with_fresh_snapshots(
            &p,
            req(&id, 2, vec![(a.clone(), stale_cursor), (b.clone(), None)]),
            |_| Ok(Partition::Project),
            object,
        )
        .unwrap();
        assert!(
            !hub.needs_checkpoint(&Partition::Project, &a),
            "no producer work for a continuing lane"
        );
        assert!(hub.needs_checkpoint(&Partition::Project, &b));
        ack(&mut conn, 2).await;
        hub.publish_delta(Partition::Project, a.clone(), &json!({"streaming": 2}))
            .unwrap();
        let frame = next(&mut conn).await;
        assert_eq!(
            (frame.scope, frame.data_type, frame.seq, frame.payload),
            (
                a.scope.clone(),
                DataType::Delta,
                Seq(at.seq.0 + 1),
                json!({"streaming": 2})
            )
        );
        assert_eq!(hub.cursor(&Partition::Project, &a).unwrap().epoch, at.epoch);
        assert!(
            futures::poll!(std::pin::pin!(conn.next())).is_pending(),
            "b waits for its own cut"
        );
        hub.checkpoint(Partition::Project, b.clone(), &json!({"b": 0}))
            .unwrap();
        assert_eq!(next(&mut conn).await.payload, json!({"b": 0}));
        assert_index(&hub);
    }

    fn snapshot_cursor(frame: &DataEnvelope) -> Cursor {
        Cursor {
            epoch: frame.epoch.clone(),
            seq: frame.seq,
        }
    }

    async fn drain_chunks(conn: &mut Connection, begin: &DataEnvelope, mut index: usize) -> usize {
        loop {
            let frame = next(conn).await;
            assert_eq!(
                (frame.epoch.as_str(), frame.seq),
                (begin.epoch.as_str(), begin.seq)
            );
            if frame.data_type == DataType::SnapshotEnd {
                return index;
            }
            let chunk: SnapshotChunk = serde_json::from_value(frame.payload).unwrap();
            assert_eq!(chunk.index, index);
            index += 1;
        }
    }

    #[tokio::test]
    async fn chunked_chat_cut_replays_queued_acks_on_worker_and_relay() {
        let worker = Arc::new(Hub::new());
        let relay = Arc::new(Hub::new());
        let topic = chat("project", Topic::ChatThread, "rollover");
        let p = principal("viewer");
        let (mut upstream, upstream_id) = open(&worker, &p).await;
        worker
            .commit(
                &p,
                req(&upstream_id, 1, vec![(topic.clone(), None)]),
                |_| Ok(Partition::Project),
            )
            .unwrap();
        ack(&mut upstream, 1).await;
        worker
            .checkpoint(Partition::Project, topic.clone(), &json!({"cut": 0}))
            .unwrap();
        let first = next(&mut upstream).await;
        relay.ingest(Partition::Project, first.clone()).unwrap();
        let (mut downstream, downstream_id) = open(&relay, &p).await;
        relay
            .commit(
                &p,
                req(&downstream_id, 1, vec![(topic.clone(), None)]),
                |_| Ok(Partition::Project),
            )
            .unwrap();
        ack(&mut downstream, 1).await;
        assert_eq!(next(&mut downstream).await.data_type, DataType::Snapshot);

        for n in 1..=3 {
            worker
                .publish_delta(Partition::Project, topic.clone(), &json!({"ack": n}))
                .unwrap();
        }
        let snapshot = "x".repeat(MAX_REPLAY_BYTES + 1);
        worker
            .checkpoint(Partition::Project, topic.clone(), &snapshot)
            .unwrap();
        worker
            .publish_delta(Partition::Project, topic.clone(), &json!({"after": true}))
            .unwrap();
        let check_ack = |record: &DataEnvelope, n| {
            assert_eq!(record.data_type, DataType::Delta);
            assert_eq!(record.epoch, first.epoch);
            assert_eq!(record.seq, Seq(n));
            assert_eq!(record.payload, json!({"ack": n}));
        };
        for n in 1..=3 {
            let record = next(&mut upstream).await;
            check_ack(&record, n);
            relay.ingest(Partition::Project, record).unwrap();
        }
        let begin = next(&mut upstream).await;
        assert_eq!(begin.data_type, DataType::SnapshotBegin);
        assert_eq!(begin.seq, Seq(4));
        relay.ingest(Partition::Project, begin).unwrap();
        loop {
            let record = next(&mut upstream).await;
            let done = record.data_type == DataType::SnapshotEnd;
            relay.ingest(Partition::Project, record).unwrap();
            if done {
                break;
            }
        }
        let after = next(&mut upstream).await;
        assert_eq!(after.payload, json!({"after": true}));
        relay.ingest(Partition::Project, after).unwrap();

        for n in 1..=3 {
            check_ack(&next(&mut downstream).await, n);
        }
        let begin = next(&mut downstream).await;
        assert_eq!(begin.data_type, DataType::SnapshotBegin);
        assert_eq!(begin.seq, Seq(4));
        assert_eq!(
            drain_chunks(&mut downstream, &begin, 0).await,
            (snapshot.len() + 2).div_ceil(CHUNK_BYTES)
        );
        let after = next(&mut downstream).await;
        assert_eq!(after.seq, Seq(5));
        assert_eq!(after.payload, json!({"after": true}));
        for hub in [worker, relay] {
            hub.forget(Partition::Project, &topic);
            assert_eq!(hub.state.lock().replay_bytes, 0);
        }
    }

    #[tokio::test]
    async fn chunked_snapshot_continues_while_another_lane_is_added() {
        let hub = Arc::new(Hub::new());
        let a = key("project", Topic::CatalogCaps);
        let b = key("project", Topic::CatalogModes);
        hub.replace(Partition::Project, a.clone(), &"x".repeat(3 * CHUNK_BYTES))
            .unwrap();
        hub.replace(Partition::Project, b.clone(), &json!("small"))
            .unwrap();
        let p = principal("viewer");
        let (mut conn, id) = open(&hub, &p).await;
        hub.commit(&p, req(&id, 1, vec![(a.clone(), None)]), |_| {
            Ok(Partition::Project)
        })
        .unwrap();
        ack(&mut conn, 1).await;
        let begin = next(&mut conn).await;
        assert_eq!(begin.data_type, DataType::SnapshotBegin);
        let first = next(&mut conn).await;
        assert_eq!(first.data_type, DataType::SnapshotChunk);
        hub.commit(
            &p,
            req(&id, 2, vec![(a.clone(), None), (b.clone(), None)]),
            |_| Ok(Partition::Project),
        )
        .unwrap();
        ack(&mut conn, 2).await;
        let mut index = 1;
        let mut small = false;
        loop {
            let frame = next(&mut conn).await;
            assert_eq!(frame.subscription_revision, 2);
            if frame.scope == b.scope && frame.topic == b.topic {
                assert_eq!(frame.payload, json!("small"));
                small = true;
                continue;
            }
            assert_ne!(
                frame.data_type,
                DataType::SnapshotBegin,
                "the transaction must not restart"
            );
            if frame.data_type == DataType::SnapshotEnd {
                break;
            }
            assert_eq!(
                serde_json::from_value::<SnapshotChunk>(frame.payload)
                    .unwrap()
                    .index,
                index
            );
            index += 1;
        }
        assert_eq!(index, (3 * CHUNK_BYTES + 2).div_ceil(CHUNK_BYTES));
        if !small {
            assert_eq!(next(&mut conn).await.payload, json!("small"));
        }
        hub.commit(
            &p,
            ControlRequest {
                connection_id: id.clone(),
                request_id: 3,
                replace: None,
                reset: Some(vec![b.clone()]),
            },
            |_| Ok(Partition::Project),
        )
        .unwrap();
        ack(&mut conn, 3).await;
        assert_eq!(next(&mut conn).await.payload, json!("small"));
        assert!(
            futures::poll!(std::pin::pin!(conn.next())).is_pending(),
            "a is not restarted by b's reset"
        );
        hub.commit(
            &p,
            ControlRequest {
                connection_id: id,
                request_id: 4,
                replace: None,
                reset: Some(vec![a.clone()]),
            },
            |_| Ok(Partition::Project),
        )
        .unwrap();
        ack(&mut conn, 4).await;
        let restarted = next(&mut conn).await;
        assert_eq!(restarted.data_type, DataType::SnapshotBegin);
        assert_eq!(drain_chunks(&mut conn, &restarted, 0).await, index);
    }

    #[tokio::test]
    async fn out_of_band_error_bursts_coalesce_without_disconnecting() {
        let hub = Arc::new(Hub::new());
        let keys: Vec<_> = (0..MAX_TOPICS)
            .map(|n| chat("project", Topic::ChatThread, &format!("c{n}")))
            .collect();
        let p = principal("viewer");
        let (mut conn, id) = open(&hub, &p).await;
        hub.commit(
            &p,
            req(&id, 1, keys.iter().map(|k| (k.clone(), None)).collect()),
            |_| Ok(Partition::Project),
        )
        .unwrap();
        ack(&mut conn, 1).await;
        for _ in 0..8 {
            for key in &keys {
                hub.topic_error(key, ErrorCode::Unavailable);
            }
        }
        assert!(hub.state.lock().clients[&id].closing.is_none());
        let mut reported = BTreeSet::new();
        for _ in 0..keys.len() {
            let ControlRecord::TopicError(error) = control(&mut conn).await else {
                panic!("coalesced key errors come before data");
            };
            assert!(reported.insert(error.scope));
        }
        assert_eq!(next(&mut conn).await.data_type, DataType::Unavailable);
        assert_index(&hub);
    }

    #[tokio::test]
    async fn broker_connections_admit_more_than_a_client_interest_set() {
        let hub = Arc::new(Hub::new());
        let keys: Vec<_> = (0..MAX_TOPICS + 1)
            .map(|n| chat("project", Topic::ChatThread, &format!("c{n}")))
            .collect();
        let interests = || keys.iter().map(|k| (k.clone(), None)).collect::<Vec<_>>();
        let client = principal("client");
        let (_conn, id) = open(&hub, &client).await;
        assert_eq!(
            hub.commit(&client, req(&id, 1, interests()), |_| Ok(
                Partition::Project
            )),
            Err(ErrorCode::InvalidControl)
        );
        let broker = principal("broker");
        let mut conn = hub
            .open_with(
                broker.clone(),
                Identity::Worker {
                    instance_id: "worker".into(),
                    project_id: "project".into(),
                },
                Limits::BROKER,
            )
            .unwrap();
        let ControlRecord::Hello(hello) = control(&mut conn).await else {
            panic!("hello first");
        };
        hub.commit(&broker, req(&hello.connection_id, 1, interests()), |_| {
            Ok(Partition::Project)
        })
        .unwrap();
        assert_eq!(hub.interests().len(), MAX_TOPICS + 1);
        assert_index(&hub);
    }

    fn remote(
        key: &TopicKey,
        epoch: &str,
        seq: u64,
        kind: DataType,
        payload: Value,
    ) -> DataEnvelope {
        DataEnvelope {
            v: VERSION,
            topic: key.topic,
            scope: key.scope.clone(),
            epoch: epoch.into(),
            seq: Seq(seq),
            subscription_revision: 1,
            data_type: kind,
            payload,
        }
    }

    #[tokio::test]
    async fn an_older_same_epoch_snapshot_never_rewinds_a_lane() {
        let hub = Arc::new(Hub::new());
        let thread = chat("project", Topic::ChatThread, "a");
        hub.ingest(
            Partition::Project,
            remote(&thread, "w", 3, DataType::Snapshot, json!({"at": 3})),
        )
        .unwrap();
        for seq in 4..=5 {
            hub.ingest(
                Partition::Project,
                remote(&thread, "w", seq, DataType::Delta, json!({"d": seq})),
            )
            .unwrap();
        }
        let p = principal("viewer");
        let (mut conn, id) = open(&hub, &p).await;
        hub.commit(
            &p,
            req(
                &id,
                1,
                vec![(
                    thread.clone(),
                    Some(Cursor {
                        epoch: "w".into(),
                        seq: Seq(5),
                    }),
                )],
            ),
            |_| Ok(Partition::Project),
        )
        .unwrap();
        ack(&mut conn, 1).await;
        hub.ingest(
            Partition::Project,
            remote(&thread, "w", 3, DataType::Snapshot, json!({"at": 3})),
        )
        .unwrap();
        hub.ingest(
            Partition::Project,
            remote(&thread, "w", 4, DataType::Delta, json!({"d": 4})),
        )
        .unwrap();
        assert_eq!(
            hub.cursor(&Partition::Project, &thread).unwrap().seq,
            Seq(5)
        );
        hub.ingest(
            Partition::Project,
            remote(&thread, "w", 6, DataType::Delta, json!({"d": 6})),
        )
        .unwrap();
        let frame = next(&mut conn).await;
        assert_eq!(
            (frame.data_type, frame.seq, frame.payload),
            (DataType::Delta, Seq(6), json!({"d": 6}))
        );
        hub.ingest(
            Partition::Project,
            remote(&thread, "w", 5, DataType::Snapshot, json!({"at": 5})),
        )
        .unwrap();
        let state = hub.state.lock();
        let topic = &state.topics[&Lane(Partition::Project, thread.clone())];
        assert_eq!(
            (topic.snapshot_seq, topic.cursor.seq),
            (Seq(5), Seq(6)),
            "re-anchored, not rewound"
        );
    }

    #[tokio::test]
    async fn global_eviction_wakes_producers_only_for_broken_watched_anchors() {
        let hub = Arc::new(Hub::new());
        let mut interests = hub.interest_changes();
        let blob = "x".repeat(200 * 1024);
        let lanes: Vec<_> = (0..12)
            .map(|n| key(&format!("p{n}"), Topic::CatalogCaps))
            .collect();
        let flood = |round: usize| {
            for lane in &lanes {
                hub.replace(Partition::Project, lane.clone(), &format!("{round}{blob}"))
                    .unwrap();
            }
        };
        interests.borrow_and_update();
        for round in 0..24 {
            flood(round);
        }
        assert!(hub.state.lock().replay_bytes <= GLOBAL_REPLAY_BYTES);
        assert!(
            !interests.has_changed().unwrap(),
            "snapshot-anchored lanes never need a wake"
        );
        let watched = chat("project", Topic::ChatThread, "streaming");
        let unwatched = chat("project", Topic::ChatThread, "idle");
        let mut round = 24;
        let mut flood_until = |key: &TopicKey| {
            while !hub.needs_checkpoint(&Partition::Project, key) {
                assert!(round < 200, "the anchor must eventually be evicted");
                flood(round);
                round += 1;
            }
        };
        hub.replace(Partition::Project, unwatched.clone(), &json!({"cut": 0}))
            .unwrap();
        hub.publish_delta(Partition::Project, unwatched.clone(), &json!({"d": 1}))
            .unwrap();
        flood_until(&unwatched);
        assert!(
            !interests.has_changed().unwrap(),
            "an unwatched broken anchor does not wake producers"
        );
        hub.replace(Partition::Project, watched.clone(), &json!({"cut": 0}))
            .unwrap();
        hub.publish_delta(Partition::Project, watched.clone(), &json!({"d": 1}))
            .unwrap();
        let p = principal("viewer");
        let (mut conn, id) = open(&hub, &p).await;
        hub.commit(&p, req(&id, 1, vec![(watched.clone(), None)]), |_| {
            Ok(Partition::Project)
        })
        .unwrap();
        interests.borrow_and_update();
        flood_until(&watched);
        assert!(
            interests.has_changed().unwrap(),
            "a broken watched anchor wakes producers"
        );
        hub.checkpoint(Partition::Project, watched.clone(), &json!({"cut": 0}))
            .unwrap();
        assert!(!hub.needs_checkpoint(&Partition::Project, &watched));
        assert!(matches!(
            control(&mut conn).await,
            ControlRecord::SubscriptionAck(_)
        ));
        let Some(WireRecord::Data(snapshot)) = conn.next().await else {
            panic!("repaired snapshot expected");
        };
        assert_eq!(
            (snapshot.data_type, snapshot.payload),
            (DataType::Snapshot, json!({"cut": 0}))
        );
    }

    #[tokio::test]
    async fn a_closed_hub_refuses_new_connections() {
        let hub = Arc::new(Hub::new());
        let p = principal("viewer");
        let (mut conn, _) = open(&hub, &p).await;
        hub.close();
        let ControlRecord::Closing(closing) = control(&mut conn).await else {
            panic!("closing expected");
        };
        assert_eq!(closing.code, ErrorCode::Shutdown);
        assert!(conn.next().await.is_none());
        let identity = Identity::Worker {
            instance_id: "worker".into(),
            project_id: "project".into(),
        };
        assert_eq!(hub.open(p, identity).err(), Some(ErrorCode::Shutdown));
    }

    #[tokio::test]
    async fn forgetting_a_project_closes_only_connections_bound_to_it() {
        let hub = Arc::new(Hub::new());
        let doomed = key("doomed", Topic::WorkerHealth);
        let kept = key("kept", Topic::WorkerHealth);
        for key in [&doomed, &kept] {
            hub.replace(Partition::Project, key.clone(), &json!("ready"))
                .unwrap();
        }
        let global = principal("global");
        let mut dashboard = hub
            .open(
                global.clone(),
                Identity::Daemon {
                    instance_id: "d".into(),
                    launch_nonce: None,
                    project_id: None,
                },
            )
            .unwrap();
        let ControlRecord::Hello(hello) = control(&mut dashboard).await else {
            panic!()
        };
        hub.commit(
            &global,
            req(
                &hello.connection_id,
                1,
                vec![(doomed.clone(), None), (kept.clone(), None)],
            ),
            |_| Ok(Partition::Project),
        )
        .unwrap();
        let scoped = principal("scoped");
        let mut project = hub
            .open(
                scoped.clone(),
                Identity::Daemon {
                    instance_id: "d".into(),
                    launch_nonce: None,
                    project_id: Some("doomed".into()),
                },
            )
            .unwrap();
        let ControlRecord::Hello(hello) = control(&mut project).await else {
            panic!()
        };
        hub.commit(
            &scoped,
            req(&hello.connection_id, 1, vec![(doomed.clone(), None)]),
            |_| Ok(Partition::Project),
        )
        .unwrap();
        ack(&mut project, 1).await;
        ack(&mut dashboard, 1).await;
        for _ in 0..2 {
            next(&mut dashboard).await;
        }
        hub.revoke_project("doomed");
        let ControlRecord::TopicError(error) = control(&mut dashboard).await else {
            panic!()
        };
        assert_eq!(
            (error.scope, error.code),
            (doomed.scope.clone(), ErrorCode::Revoked)
        );
        hub.replace(Partition::Project, kept.clone(), &json!("still"))
            .unwrap();
        assert_eq!(next(&mut dashboard).await.payload, json!("still"));
        let ControlRecord::Closing(closing) = control(&mut project).await else {
            panic!()
        };
        assert_eq!(closing.code, ErrorCode::Revoked);
        assert_index(&hub);
    }

    #[tokio::test]
    async fn demand_advances_on_new_subscriptions_and_resets_only() {
        let hub = Arc::new(Hub::new());
        let thread = chat("project", Topic::ChatThread, "a");
        let p = principal("viewer");
        let (_conn, id) = open(&hub, &p).await;
        assert_eq!(hub.demand(&Partition::Project, &thread), None);
        hub.commit(&p, req(&id, 1, vec![(thread.clone(), None)]), |_| {
            Ok(Partition::Project)
        })
        .unwrap();
        let first = hub.demand(&Partition::Project, &thread).unwrap();
        hub.commit(
            &p,
            req(
                &id,
                2,
                vec![
                    (thread.clone(), None),
                    (key("project", Topic::CatalogCaps), None),
                ],
            ),
            |_| Ok(Partition::Project),
        )
        .unwrap();
        assert_eq!(
            hub.demand(&Partition::Project, &thread),
            Some(first),
            "continuing lane keeps its demand"
        );
        hub.commit(
            &p,
            ControlRequest {
                connection_id: id,
                request_id: 3,
                replace: None,
                reset: Some(vec![thread.clone()]),
            },
            |_| Ok(Partition::Project),
        )
        .unwrap();
        assert!(hub.demand(&Partition::Project, &thread).unwrap() > first);
    }

    #[tokio::test(start_paused = true)]
    async fn undrained_connections_are_evicted_only_when_capacity_is_needed() {
        let hub = Arc::new(Hub::new());
        let p = principal("viewer");
        let identity = || Identity::Worker {
            instance_id: "worker".into(),
            project_id: "project".into(),
        };
        let stuck: Vec<_> = (0..MAX_CONNECTIONS)
            .map(|_| hub.open(p.clone(), identity()).unwrap())
            .collect();
        assert_eq!(
            hub.open(p.clone(), identity()).err(),
            Some(ErrorCode::Unavailable)
        );
        tokio::time::advance(Duration::from_millis(HEARTBEAT_DEADLINE_MS + 1)).await;
        let fresh = hub.open(p.clone(), identity()).unwrap();
        assert_eq!(hub.state.lock().clients.len(), 1);
        drop(stuck);
        drop(fresh);
        assert!(hub.state.lock().clients.is_empty());
    }

    #[tokio::test]
    async fn wire_lines_splice_payload_bytes_and_overdeep_payloads_are_refused() {
        let hub = Arc::new(Hub::new());
        let topic = key("project", Topic::CatalogCaps);
        hub.replace(
            Partition::Project,
            topic.clone(),
            &json!({"a": [1, {"b": "c\"d"}]}),
        )
        .unwrap();
        let p = principal("viewer");
        let (mut conn, id) = open(&hub, &p).await;
        hub.commit(&p, req(&id, 1, vec![(topic.clone(), None)]), |_| {
            Ok(Partition::Project)
        })
        .unwrap();
        assert!(conn
            .next_line()
            .await
            .unwrap()
            .contains(r#""type":"subscription_ack""#));
        let line = conn.next_line().await.unwrap();
        let WireRecord::Data(frame) = serde_json::from_str::<WireRecord>(&line).unwrap() else {
            panic!("data line");
        };
        assert_eq!(frame.payload, json!({"a": [1, {"b": "c\"d"}]}));
        assert!(
            line.ends_with(r#""payload":{"a":[1,{"b":"c\"d"}]}}"#),
            "{line}"
        );
        let deep = (0..=MAX_PAYLOAD_DEPTH).fold(json!(0), |inner, _| json!([inner]));
        assert!(matches!(
            hub.replace(Partition::Project, topic, &deep),
            Err(PublishError::Encode)
        ));
    }

    fn frame_key(tab: &str) -> TopicKey {
        TopicKey {
            topic: Topic::BrowserFrame,
            scope: Scope::Project {
                project_id: "project".into(),
                chat_id: None,
                resource_id: Some(tab.into()),
                variant: None,
            },
        }
    }

    fn credited(id: &str, n: u64, keys: Vec<(TopicKey, Option<u32>)>) -> ControlRequest {
        ControlRequest {
            connection_id: id.into(),
            request_id: n,
            replace: Some(
                keys.into_iter()
                    .map(|(k, credits)| Interest {
                        topic: k.topic,
                        scope: k.scope,
                        cursor: None,
                        credits,
                    })
                    .collect(),
            ),
            reset: None,
        }
    }

    fn frame_ack(id: &str, key: &TopicKey, seq: Seq) -> AckRequest {
        AckRequest {
            connection_id: id.into(),
            topic: key.topic,
            scope: key.scope.clone(),
            seq,
        }
    }

    async fn idle(conn: &mut Connection, wait: Duration) -> bool {
        tokio::time::timeout(wait, conn.next()).await.is_err()
    }

    #[tokio::test(start_paused = true)]
    async fn withdrawn_frame_is_unavailable_without_a_reset_and_recovers_on_the_same_interest() {
        let hub = Arc::new(Hub::new());
        let frame = frame_key("retired");
        let sibling = frame_key("live");
        let p = principal("viewer");
        let (mut conn, id) = open(&hub, &p).await;
        hub.commit_with_fresh_snapshots(
            &p,
            credited(
                &id,
                1,
                vec![(frame.clone(), Some(1)), (sibling.clone(), Some(1))],
            ),
            |_| Ok(Partition::Project),
            |_| true,
        )
        .unwrap();
        ack(&mut conn, 1).await;
        hub.replace(Partition::Project, frame.clone(), &json!("old"))
            .unwrap();
        let old = next(&mut conn).await;
        assert_eq!(old.payload, json!("old"));
        hub.checkpoint_unavailable(Partition::Project, frame.clone());
        let loss = next(&mut conn).await;
        assert_eq!(loss.data_type, DataType::Unavailable);
        assert_eq!(loss.scope, frame.scope);
        assert_eq!(loss.payload["code"], "unavailable");
        hub.replace(Partition::Project, sibling.clone(), &json!("independent"))
            .unwrap();
        let other = next(&mut conn).await;
        assert_eq!(other.scope, sibling.scope);
        assert_eq!(other.payload, json!("independent"));
        hub.ack(&p, &frame_ack(&id, &frame, old.seq)).unwrap();
        hub.replace(Partition::Project, frame.clone(), &json!("fresh"))
            .unwrap();
        let fresh = next(&mut conn).await;
        assert_eq!(fresh.data_type, DataType::Snapshot);
        assert_eq!(fresh.payload, json!("fresh"));
        assert!(fresh.seq > old.seq);
        hub.forget(Partition::Project, &frame);
        let closed = next(&mut conn).await;
        assert_eq!(closed.data_type, DataType::Unavailable);
        assert_eq!(closed.scope, frame.scope);
    }

    #[tokio::test(start_paused = true)]
    async fn a_credited_frame_lane_waits_for_an_ack_then_delivers_only_the_newest_frame() {
        let hub = Arc::new(Hub::new());
        let frame = frame_key("tab");
        let status = key("project", Topic::BrowserStatus);
        let p = principal("viewer");
        hub.replace(Partition::Project, frame.clone(), &json!({"n": 0}))
            .unwrap();
        hub.replace(Partition::Project, status.clone(), &json!("idle"))
            .unwrap();
        let (mut conn, id) = open(&hub, &p).await;
        hub.commit(
            &p,
            credited(
                &id,
                1,
                vec![(frame.clone(), Some(1)), (status.clone(), None)],
            ),
            |_| Ok(Partition::Project),
        )
        .unwrap();
        ack(&mut conn, 1).await;
        let (a, b) = (next(&mut conn).await, next(&mut conn).await);
        let first = if a.topic == Topic::BrowserFrame { a } else { b };
        assert_eq!(first.payload, json!({"n": 0}));
        for n in 1..=5 {
            hub.replace(Partition::Project, frame.clone(), &json!({"n": n}))
                .unwrap();
        }
        assert!(
            idle(&mut conn, Duration::from_millis(500)).await,
            "an unacked credit holds every further frame"
        );
        hub.replace(Partition::Project, status.clone(), &json!("busy"))
            .unwrap();
        let other = next(&mut conn).await;
        assert_eq!(
            (other.topic, other.payload),
            (Topic::BrowserStatus, json!("busy"))
        );
        hub.commit(
            &p,
            credited(&id, 2, vec![(frame.clone(), Some(1)), (status, None)]),
            |_| Ok(Partition::Project),
        )
        .unwrap();
        ack(&mut conn, 2).await;
        assert!(idle(&mut conn, Duration::from_millis(500)).await);
        hub.ack(&p, &frame_ack(&id, &frame, first.seq)).unwrap();
        let newest = next(&mut conn).await;
        assert_eq!(
            (newest.seq, newest.payload),
            (Seq(first.seq.0 + 5), json!({"n": 5}))
        );
        assert!(idle(&mut conn, Duration::from_millis(500)).await);
        assert_eq!(
            hub.ack(&p, &frame_ack(&id, &frame, first.seq)),
            Err(ErrorCode::NotFound),
            "an ack releases exactly one record once"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn ack_timeout_regrants_only_one_credit() {
        let hub = Arc::new(Hub::new());
        let frame = frame_key("tab");
        let p = principal("viewer");
        let (mut conn, id) = open(&hub, &p).await;
        hub.replace(Partition::Project, frame.clone(), &json!(1))
            .unwrap();
        hub.commit(&p, credited(&id, 1, vec![(frame.clone(), Some(2))]), |_| {
            Ok(Partition::Project)
        })
        .unwrap();
        ack(&mut conn, 1).await;
        let first = next(&mut conn).await;
        hub.replace(Partition::Project, frame.clone(), &json!(2))
            .unwrap();
        let second = next(&mut conn).await;
        hub.replace(Partition::Project, frame.clone(), &json!(3))
            .unwrap();
        let blocked_at = Instant::now();
        assert!(idle(&mut conn, ACK_TIMEOUT - Duration::from_millis(1)).await);
        let third = next(&mut conn).await;
        assert_eq!(third.payload, json!(3));
        assert_eq!(blocked_at.elapsed(), ACK_TIMEOUT);
        hub.replace(Partition::Project, frame.clone(), &json!(4))
            .unwrap();
        assert!(
            idle(&mut conn, ACK_TIMEOUT - Duration::from_millis(1)).await,
            "one timeout regrants one credit, not the whole window"
        );
        assert_eq!(
            hub.ack(&p, &frame_ack(&id, &frame, first.seq)),
            Err(ErrorCode::NotFound)
        );
        hub.ack(&p, &frame_ack(&id, &frame, second.seq)).unwrap();
        assert_eq!(next(&mut conn).await.payload, json!(4));
        hub.ack(&p, &frame_ack(&id, &frame, third.seq)).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_chunked_frame_takes_one_credit_and_a_superseded_one_returns_it() {
        let hub = Arc::new(Hub::new());
        let frame = frame_key("tab");
        let p = principal("viewer");
        let large = |n: u64| json!({"n": n, "data": "x".repeat(CHUNK_BYTES * 2)});
        hub.replace(Partition::Project, frame.clone(), &large(1))
            .unwrap();
        let (mut conn, id) = open(&hub, &p).await;
        hub.commit(&p, credited(&id, 1, vec![(frame.clone(), Some(1))]), |_| {
            Ok(Partition::Project)
        })
        .unwrap();
        ack(&mut conn, 1).await;
        let begin = next(&mut conn).await;
        assert_eq!(begin.data_type, DataType::SnapshotBegin);
        assert_eq!(next(&mut conn).await.data_type, DataType::SnapshotChunk);
        hub.replace(Partition::Project, frame.clone(), &large(2))
            .unwrap();
        let superseded_at = Instant::now();
        let restarted = next(&mut conn).await;
        assert_eq!(
            superseded_at.elapsed(),
            Duration::ZERO,
            "the restarted record needs no ack timeout"
        );
        assert_eq!(
            (restarted.data_type, restarted.seq),
            (DataType::SnapshotBegin, Seq(begin.seq.0 + 1)),
            "a superseded partial record does not keep its credit"
        );
        assert_eq!(
            hub.ack(&p, &frame_ack(&id, &frame, begin.seq)),
            Err(ErrorCode::NotFound)
        );
        let mut kinds = Vec::new();
        loop {
            let line = next(&mut conn).await;
            assert_eq!(line.seq, restarted.seq);
            kinds.push(line.data_type);
            if line.data_type == DataType::SnapshotEnd {
                break;
            }
        }
        assert!(kinds[..kinds.len() - 1]
            .iter()
            .all(|kind| *kind == DataType::SnapshotChunk));
        hub.replace(Partition::Project, frame.clone(), &json!({"n": 3}))
            .unwrap();
        assert!(idle(&mut conn, Duration::from_millis(500)).await);
        hub.ack(&p, &frame_ack(&id, &frame, restarted.seq)).unwrap();
        assert_eq!(next(&mut conn).await.payload, json!({"n": 3}));
    }

    #[tokio::test]
    async fn unknown_acks_and_invalid_credits_use_the_wire_contract() {
        let hub = Arc::new(Hub::new());
        let frame = frame_key("tab");
        let status = key("project", Topic::BrowserStatus);
        let p = principal("viewer");
        let (mut conn, id) = open(&hub, &p).await;
        for (n, (key, credits)) in [
            (frame.clone(), Some(0)),
            (frame.clone(), Some(MAX_CREDITS + 1)),
            (status.clone(), Some(1)),
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(
                hub.commit(
                    &p,
                    credited(&id, n as u64 + 1, vec![(key.clone(), credits)]),
                    |_| { Ok(Partition::Project) }
                ),
                Err(ErrorCode::InvalidControl)
            );
            let ControlRecord::TopicError(error) = control(&mut conn).await else {
                panic!("refused interest reports a topic error");
            };
            assert_eq!(
                (error.topic, error.code, error.request_id),
                (key.topic, ErrorCode::InvalidControl, Some(n as u64 + 1))
            );
        }
        assert!(hub.interests().is_empty());
        hub.replace(Partition::Project, frame.clone(), &json!(1))
            .unwrap();
        hub.commit(
            &p,
            credited(&id, 9, vec![(frame.clone(), Some(MAX_CREDITS))]),
            |_| Ok(Partition::Project),
        )
        .unwrap();
        ack(&mut conn, 1).await;
        let delivered = next(&mut conn).await;
        let stranger = principal("stranger");
        for (who, request) in [
            (&p, frame_ack("missing", &frame, delivered.seq)),
            (&stranger, frame_ack(&id, &frame, delivered.seq)),
            (&p, frame_ack(&id, &frame, Seq(delivered.seq.0 + 1))),
            (&p, frame_ack(&id, &status, delivered.seq)),
            (&p, frame_ack(&id, &frame_key("other"), delivered.seq)),
        ] {
            assert_eq!(hub.ack(who, &request), Err(ErrorCode::NotFound));
        }
        hub.ack(&p, &frame_ack(&id, &frame, delivered.seq)).unwrap();
    }
}
