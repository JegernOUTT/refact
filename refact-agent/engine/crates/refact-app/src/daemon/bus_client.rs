//! One event-bus connection per project, shared by any number of topic subscriptions.
//!
//! The connection lives as long as something is subscribed, and keeps the project's engine awake.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine};
use futures::future::BoxFuture;
use futures::task::AtomicWaker;
use futures::{FutureExt, Stream, StreamExt};
use parking_lot::Mutex;
use refact_acp::backend::{Closed, Frame, Subscription};
use refact_runtime_api::event_bus::{
    ControlRequest, Cursor, Hello, Identity, Interest, Scope, Seq, SnapshotBegin, SnapshotChunk,
    SnapshotEnd, SubscriptionAck, Topic, TopicKey, MAX_CONTROL_BYTES, MAX_RECORD_BYTES, MAX_TOPICS,
    VERSION,
};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::daemon::chat_client::{daemon_base_url, open_bus, ChatClientError};
use crate::daemon::state::DaemonInfo;

const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the stream may take to name the topic because of which a control was refused.
const REFUSAL_TIMEOUT: Duration = Duration::from_secs(1);
const FIRST_RETRY_MS: u64 = 400;
const MAX_RETRY_MS: u64 = 5_000;
const MAX_SNAPSHOT_BYTES: usize = 64 * 1024 * 1024;
const MAX_WAITING_FRAMES: usize = 8192;
const MAX_WAITING_BYTES: usize = 32 * 1024 * 1024;
const CONTROL_OVERHEAD_BYTES: usize = 256;

#[derive(Clone, Debug)]
pub(crate) struct Endpoint {
    pub base_url: String,
    pub token: Option<String>,
    pub launch_nonce: Option<String>,
}

impl From<&DaemonInfo> for Endpoint {
    fn from(info: &DaemonInfo) -> Self {
        Self {
            base_url: daemon_base_url(info),
            token: info.auth_token.clone(),
            launch_nonce: info.launch_nonce.clone(),
        }
    }
}

/// Where the daemon is now. Asked before every connection, because a restart changes it.
pub(crate) type Discover =
    Arc<dyn Fn() -> BoxFuture<'static, Result<Endpoint, String>> + Send + Sync>;

/// Resolves, with the reason, once the user has stopped the project.
pub(crate) type UntilStopped = Arc<dyn Fn() -> BoxFuture<'static, String> + Send + Sync>;

#[derive(Clone)]
pub(crate) struct BusClient(Arc<Shared>);

struct Shared {
    project_id: String,
    http: reqwest::Client,
    discover: Discover,
    until_stopped: UntilStopped,
    topics: Mutex<Topics>,
    changed: watch::Sender<u64>,
}

#[derive(Default)]
struct Topics {
    mailboxes: BTreeMap<TopicKey, Vec<Arc<Mailbox>>>,
    /// Topics that need a new snapshot. What arrives for them before it was asked for is outdated.
    fresh: BTreeSet<TopicKey>,
    /// A task serves the topics.
    running: bool,
    /// Somebody just subscribed, so a pending reconnect need not wait.
    hurry: bool,
}

impl Topics {
    fn publish(&self, key: &TopicKey, frame: Frame, bytes: usize) {
        for mailbox in self.mailboxes.get(key).into_iter().flatten() {
            mailbox.push(frame.clone(), bytes);
        }
    }

    fn close(&mut self, key: &TopicKey, reason: Closed) {
        self.fresh.remove(key);
        for mailbox in self.mailboxes.remove(key).into_iter().flatten() {
            mailbox.push(Frame::Closed(reason.clone()), 0);
        }
    }

    /// Chats end with their project. Its other topics go on when the user opens it again.
    fn end_chats(&mut self, reason: &str) {
        let chats: Vec<TopicKey> = self
            .mailboxes
            .keys()
            .filter(|key| is_chat(key))
            .cloned()
            .collect();
        for key in chats {
            self.close(&key, Closed::Ended(reason.to_owned()));
        }
    }

    fn has_room_for(&self, key: &TopicKey) -> bool {
        self.mailboxes.contains_key(key)
            || (self.mailboxes.len() < MAX_TOPICS
                && self
                    .mailboxes
                    .keys()
                    .chain([key])
                    .map(wire_bytes)
                    .sum::<usize>()
                    + CONTROL_OVERHEAD_BYTES
                    <= MAX_CONTROL_BYTES)
    }
}

fn is_chat(key: &TopicKey) -> bool {
    matches!(
        key.scope,
        Scope::Project {
            chat_id: Some(_),
            ..
        }
    )
}

fn interest(key: &TopicKey) -> Interest {
    Interest {
        topic: key.topic,
        scope: key.scope.clone(),
        cursor: None,
        credits: None,
    }
}

fn wire_bytes(key: &TopicKey) -> usize {
    serde_json::to_vec(&interest(key)).map_or(0, |json| json.len() + 1)
}

impl BusClient {
    pub(crate) fn new(
        project_id: String,
        http: reqwest::Client,
        discover: Discover,
        until_stopped: UntilStopped,
    ) -> Self {
        Self(Arc::new(Shared {
            project_id,
            http,
            discover,
            until_stopped,
            topics: Mutex::default(),
            changed: watch::Sender::new(0),
        }))
    }

    pub(crate) fn subscribe(&self, topic: refact_acp::backend::Topic) -> Subscription {
        let Some(known) = Topic::ALL.iter().find(|known| known.name() == topic.name) else {
            return refused(format!("Refact has no topic {}", topic.name));
        };
        let key = TopicKey {
            topic: *known,
            scope: Scope::Project {
                project_id: self.0.project_id.clone(),
                chat_id: topic.chat_id,
                resource_id: topic.resource_id,
                variant: topic.variant,
            },
        };
        let mailbox = Arc::new(Mailbox::default());
        {
            let mut topics = self.0.topics.lock();
            if !topics.has_room_for(&key) {
                return refused(format!(
                    "Refact follows at most {MAX_TOPICS} topics of a project at a time. Close some sessions first."
                ));
            }
            topics
                .mailboxes
                .entry(key.clone())
                .or_default()
                .push(mailbox.clone());
            topics.fresh.insert(key.clone());
            topics.hurry = true;
            if !std::mem::replace(&mut topics.running, true) {
                tokio::spawn(self.0.clone().serve());
            }
        }
        self.0.changed();
        Subscription::new(Reader {
            mailbox,
            key,
            shared: self.0.clone(),
        })
    }

    #[cfg(test)]
    fn is_connected(&self) -> bool {
        self.0.topics.lock().running
    }
}

fn refused(reason: String) -> Subscription {
    Subscription::new(futures::stream::iter([Frame::Closed(Closed::Ended(
        reason,
    ))]))
}

/// The frames one subscriber has not read yet.
#[derive(Default)]
struct Mailbox {
    queue: Mutex<Queue>,
    waker: AtomicWaker,
}

#[derive(Default)]
struct Queue {
    frames: VecDeque<(Frame, usize)>,
    bytes: usize,
    /// Nothing is missing since the last snapshot.
    current: bool,
    /// `Stale` was sent since the last snapshot.
    warned: bool,
    /// Frames were dropped. A new snapshot is asked for once the reader has caught up.
    behind: bool,
    closed: bool,
}

impl Queue {
    fn put(&mut self, frame: Frame, bytes: usize) {
        self.bytes += bytes;
        self.frames.push_back((frame, bytes));
    }

    fn is_full(&self, bytes: usize) -> bool {
        !self.frames.is_empty()
            && (self.frames.len() >= MAX_WAITING_FRAMES || self.bytes + bytes > MAX_WAITING_BYTES)
    }
}

impl Mailbox {
    fn push(&self, frame: Frame, bytes: usize) {
        let mut queue = self.queue.lock();
        if queue.closed {
            return;
        }
        match &frame {
            Frame::Closed(_) => queue.closed = true,
            _ if queue.behind => return,
            Frame::Delta(_) if !queue.current => return,
            Frame::Stale(_) if queue.warned => return,
            Frame::Stale(_) => {
                queue.current = false;
                queue.warned = true;
            }
            Frame::Snapshot(_) | Frame::Delta(_) if queue.is_full(bytes) => {
                queue.frames.clear();
                queue.bytes = 0;
                queue.current = false;
                queue.warned = true;
                queue.behind = true;
                queue.put(
                    Frame::Stale("Updates arrived faster than they were handled".into()),
                    0,
                );
                drop(queue);
                self.waker.wake();
                return;
            }
            Frame::Snapshot(_) => {
                queue.current = true;
                queue.warned = false;
            }
            Frame::Delta(_) => {}
        }
        queue.put(frame, bytes);
        drop(queue);
        self.waker.wake();
    }
}

struct Reader {
    mailbox: Arc<Mailbox>,
    key: TopicKey,
    shared: Arc<Shared>,
}

impl Stream for Reader {
    type Item = Frame;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Frame>> {
        self.mailbox.waker.register(cx.waker());
        let (frame, caught_up) = {
            let mut queue = self.mailbox.queue.lock();
            let Some((frame, bytes)) = queue.frames.pop_front() else {
                return if queue.closed {
                    Poll::Ready(None)
                } else {
                    Poll::Pending
                };
            };
            queue.bytes -= bytes;
            let caught_up = queue.behind && !queue.closed && queue.frames.is_empty();
            queue.behind &= !caught_up;
            (frame, caught_up)
        };
        if caught_up {
            self.shared.topics.lock().fresh.insert(self.key.clone());
            self.shared.changed();
        }
        Poll::Ready(Some(frame))
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        {
            let mut topics = self.shared.topics.lock();
            let Some(mailboxes) = topics.mailboxes.get_mut(&self.key) else {
                return;
            };
            mailboxes.retain(|mailbox| !Arc::ptr_eq(mailbox, &self.mailbox));
            if !mailboxes.is_empty() {
                return;
            }
            topics.mailboxes.remove(&self.key);
            topics.fresh.remove(&self.key);
        }
        self.shared.changed();
    }
}

/// Why a connection ended.
enum Lost {
    /// Worth another attempt.
    Retry(&'static str),
    Ended(&'static str),
}

const PROTOCOL: Lost = Lost::Retry("Refact's event bus sent something unexpected");

impl Shared {
    fn changed(&self) {
        self.changed
            .send_modify(|count| *count = count.wrapping_add(1));
    }

    async fn serve(self: Arc<Self>) {
        let mut attempt = 0u32;
        loop {
            {
                let mut topics = self.topics.lock();
                topics.hurry = false;
                if topics.mailboxes.is_empty() {
                    topics.running = false;
                    return;
                }
            }
            let mut acknowledged = None;
            let lost = tokio::select! {
                lost = self.session(&mut acknowledged) => lost,
                _ = self.wait_until(|topics| topics.mailboxes.is_empty()) => continue,
            };
            match lost {
                Lost::Ended(reason) => {
                    tracing::info!(project = %self.project_id, reason, "event bus ended");
                    let mut topics = self.topics.lock();
                    let keys: Vec<TopicKey> = topics.mailboxes.keys().cloned().collect();
                    for key in keys {
                        topics.close(&key, Closed::Ended(reason.into()));
                    }
                }
                Lost::Retry(reason) => {
                    tracing::info!(project = %self.project_id, reason, "event bus lost");
                    {
                        let topics = self.topics.lock();
                        for key in topics.mailboxes.keys() {
                            topics.publish(key, Frame::Stale(reason.into()), 0);
                        }
                    }
                    let steady = Duration::from_millis(MAX_RETRY_MS);
                    if acknowledged.is_some_and(|since: Instant| since.elapsed() >= steady) {
                        attempt = 0;
                    }
                    let _ = tokio::time::timeout(
                        retry_delay(attempt),
                        self.wait_until(|topics| topics.hurry || topics.mailboxes.is_empty()),
                    )
                    .await;
                    attempt = attempt.saturating_add(1);
                }
            }
        }
    }

    async fn wait_until(&self, reached: impl Fn(&Topics) -> bool) {
        let mut changes = self.changed.subscribe();
        while !reached(&self.topics.lock()) {
            if changes.changed().await.is_err() {
                return;
            }
        }
    }

    /// Serves one connection until it is lost.
    async fn session(&self, acknowledged: &mut Option<Instant>) -> Lost {
        let endpoint = match (self.discover)().await {
            Ok(endpoint) => endpoint,
            Err(error) => {
                tracing::debug!(project = %self.project_id, error, "no daemon to connect to");
                return Lost::Retry("Refact is not running");
            }
        };
        let url = format!("{}/p/{}/v1/event-bus", endpoint.base_url, self.project_id);
        let (hello, mut events) = match open_bus(&self.http, &url, endpoint.token.as_deref()).await
        {
            Ok(opened) => opened,
            Err(ChatClientError::Status {
                status: 404, ..
            }) => return Lost::Ended("Refact does not know this project any more"),
            Err(ChatClientError::Status {
                status: 403, ..
            }) => return Lost::Ended("Refact refused access to this project"),
            Err(_) => return Lost::Retry("The connection to Refact was lost"),
        };
        if !self.is_expected(&hello, &endpoint) {
            return PROTOCOL;
        }
        let silence = Duration::from_millis(hello.heartbeat_deadline_ms);
        let mut link = Link::new(hello.connection_id);
        let mut changes = self.changed.subscribe();
        let deadline = tokio::time::sleep(silence);
        tokio::pin!(deadline);
        let mut stopped = None;
        loop {
            {
                let mut topics = self.topics.lock();
                if let Some(request) = link.next_request(&mut topics) {
                    link.send(self.control(&url, &endpoint, &request));
                }
                if !link.has_cut_off(&topics) {
                    stopped = None;
                } else if stopped.is_none() {
                    stopped = Some((self.until_stopped)());
                }
            }
            let received = tokio::select! {
                event = events.next() => match event {
                    Some(Ok(event)) => {
                        deadline.as_mut().reset(Instant::now() + silence);
                        if event.data.is_empty() {
                            continue;
                        }
                        link.receive(&event.data, &mut self.topics.lock())
                    }
                    Some(Err(_)) | None => Err(Lost::Retry("The connection to Refact was lost")),
                },
                () = deadline.as_mut() => Err(Lost::Retry("Refact's event bus fell silent")),
                answered = link.answered() => answered,
                reason = async {
                    match &mut stopped {
                        Some(stopped) => stopped.await,
                        None => std::future::pending().await,
                    }
                } => {
                    stopped = None;
                    link.cut_off.clear();
                    self.topics.lock().end_chats(&reason);
                    Ok(())
                }
                changed = changes.changed() => {
                    changed.map_err(|_| Lost::Retry("The connection to Refact was lost"))
                }
            };
            if let Err(lost) = received {
                return lost;
            }
            if acknowledged.is_none() && link.revision > 0 {
                *acknowledged = Some(Instant::now());
                tracing::debug!(project = %self.project_id, "event bus connected");
            }
        }
    }

    fn is_expected(&self, hello: &Hello, endpoint: &Endpoint) -> bool {
        hello.heartbeat_deadline_ms > 0
            && matches!(&hello.identity, Identity::Daemon {
                launch_nonce,
                project_id: Some(project_id),
                ..
            } if *project_id == self.project_id && *launch_nonce == endpoint.launch_nonce)
    }

    fn control(
        &self,
        url: &str,
        endpoint: &Endpoint,
        request: &ControlRequest,
    ) -> BoxFuture<'static, Option<u16>> {
        let mut call = self.http.post(format!("{url}/control")).json(request);
        if let Some(token) = &endpoint.token {
            call = call.bearer_auth(token);
        }
        async move {
            call.send()
                .await
                .ok()
                .map(|answer| answer.status().as_u16())
        }
        .boxed()
    }
}

fn retry_delay(attempt: u32) -> Duration {
    let cap = (FIRST_RETRY_MS << attempt.min(8)).min(MAX_RETRY_MS);
    Duration::from_millis(cap / 2 + rand::random::<u64>() % (cap / 2 + 1))
}

/// What is known about one connection.
struct Link {
    connection_id: String,
    revision: u64,
    last_request: u64,
    committed: BTreeSet<TopicKey>,
    pending: Option<Pending>,
    tracks: HashMap<TopicKey, Track>,
    /// Chats that lost their engine and have not heard from one since.
    cut_off: BTreeSet<TopicKey>,
}

struct Pending {
    request_id: u64,
    topics: BTreeSet<TopicKey>,
    /// Those that start over with a snapshot.
    refreshed: BTreeSet<TopicKey>,
    answer: Option<BoxFuture<'static, Option<u16>>>,
    deadline: Instant,
}

/// Where one topic's stream is.
#[derive(Default)]
struct Track {
    cursor: Option<Cursor>,
    chunks: Option<Chunks>,
    /// Only a snapshot helps.
    awaiting: bool,
}

struct Chunks {
    cursor: Cursor,
    /// Absent for a snapshot that says nothing new.
    begin: Option<SnapshotBegin>,
    next: usize,
    bytes: Vec<u8>,
}

/// Any record. Unknown fields, kinds and codes must not break the connection.
#[derive(Deserialize)]
struct Record {
    v: u8,
    topic: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    payload: Value,
    #[serde(default)]
    scope: Value,
    #[serde(default)]
    epoch: String,
    #[serde(default)]
    seq: Seq,
    #[serde(default)]
    subscription_revision: u64,
}

#[derive(Deserialize)]
struct Refusal {
    topic: String,
    scope: Value,
    code: String,
    #[serde(default)]
    request_id: Option<u64>,
}

fn topic_key(topic: &str, scope: Value) -> Option<TopicKey> {
    Some(TopicKey {
        topic: *Topic::ALL.iter().find(|known| known.name() == topic)?,
        scope: serde_json::from_value(scope).ok()?,
    })
}

impl Link {
    fn new(connection_id: String) -> Self {
        Self {
            connection_id,
            revision: 0,
            last_request: 0,
            committed: BTreeSet::new(),
            pending: None,
            tracks: HashMap::new(),
            cut_off: BTreeSet::new(),
        }
    }

    fn has_cut_off(&mut self, topics: &Topics) -> bool {
        self.cut_off
            .retain(|key| topics.mailboxes.contains_key(key));
        !self.cut_off.is_empty()
    }

    fn publish(&mut self, key: &TopicKey, frame: Frame, bytes: usize, topics: &Topics) {
        match &frame {
            Frame::Stale(_) if is_chat(key) => {
                self.cut_off.insert(key.clone());
            }
            Frame::Snapshot(_) => {
                self.cut_off.remove(key);
            }
            _ => {}
        }
        topics.publish(key, frame, bytes);
    }

    /// The next control that brings the connection in line with the subscriptions. One at a time.
    fn next_request(&mut self, topics: &mut Topics) -> Option<ControlRequest> {
        if self.pending.is_some() {
            return None;
        }
        let wanted: BTreeSet<TopicKey> = topics.mailboxes.keys().cloned().collect();
        let replace = self.last_request == 0 || wanted != self.committed;
        let refreshed: BTreeSet<TopicKey> = if replace {
            wanted.difference(&self.committed).cloned().collect()
        } else {
            topics.fresh.intersection(&wanted).cloned().collect()
        };
        if !replace && refreshed.is_empty() {
            return None;
        }
        topics.fresh.retain(|key| !refreshed.contains(key));
        self.last_request += 1;
        let request = ControlRequest {
            connection_id: self.connection_id.clone(),
            request_id: self.last_request,
            replace: replace.then(|| wanted.iter().map(interest).collect()),
            reset: (!replace).then(|| refreshed.iter().cloned().collect()),
        };
        self.pending = Some(Pending {
            request_id: self.last_request,
            topics: wanted,
            refreshed,
            answer: None,
            deadline: Instant::now() + CONTROL_TIMEOUT,
        });
        Some(request)
    }

    fn send(&mut self, answer: BoxFuture<'static, Option<u16>>) {
        if let Some(pending) = &mut self.pending {
            pending.answer = Some(answer);
        }
    }

    /// The HTTP side of a control. Its success is only known from the acknowledgment on the stream.
    async fn answered(&mut self) -> Result<(), Lost> {
        let Some(pending) = &mut self.pending else {
            return std::future::pending().await;
        };
        let status = tokio::select! {
            () = tokio::time::sleep_until(pending.deadline) => {
                return Err(Lost::Retry("Refact did not accept the subscription"));
            }
            status = async {
                match &mut pending.answer {
                    Some(answer) => answer.await,
                    None => std::future::pending().await,
                }
            } => status,
        };
        pending.answer = None;
        match status {
            Some(200..=299) => Ok(()),
            Some(400 | 403 | 404 | 422) => {
                pending.deadline = pending.deadline.min(Instant::now() + REFUSAL_TIMEOUT);
                Ok(())
            }
            _ => Err(Lost::Retry("Refact did not accept the subscription")),
        }
    }

    fn receive(&mut self, data: &str, topics: &mut Topics) -> Result<(), Lost> {
        if data.len() > MAX_RECORD_BYTES {
            return Err(PROTOCOL);
        }
        let record: Record = serde_json::from_str(data).map_err(|_| PROTOCOL)?;
        if record.v != VERSION {
            return Err(PROTOCOL);
        }
        if record.topic == "_bus" {
            return match record.kind.as_str() {
                "subscription_ack" => {
                    self.acknowledge(serde_json::from_value(record.payload).map_err(|_| PROTOCOL)?)
                }
                "topic_error" => {
                    let refusal = serde_json::from_value(record.payload).map_err(|_| PROTOCOL)?;
                    self.refuse(refusal, topics);
                    Ok(())
                }
                "closing" => Err(Lost::Retry("Refact closed the connection")),
                "hello" => Err(PROTOCOL),
                _ => Ok(()),
            };
        }
        if record.subscription_revision < self.revision {
            return Ok(());
        }
        if record.subscription_revision > self.revision {
            return Err(PROTOCOL);
        }
        let Some(key) = topic_key(&record.topic, record.scope) else {
            return Ok(());
        };
        if !self.committed.contains(&key)
            || !topics.mailboxes.contains_key(&key)
            || self.is_starting_over(&key, topics)
        {
            return Ok(());
        }
        let cursor = Cursor {
            epoch: record.epoch,
            seq: record.seq,
        };
        let track = self.tracks.entry(key.clone()).or_default();
        match track.advance(&record.kind, cursor, record.payload, data.len()) {
            Step::Nothing => {}
            Step::Publish(frame, bytes) => self.publish(&key, frame, bytes, topics),
            Step::Lost(reason) => {
                *track = Track {
                    awaiting: true,
                    ..Track::default()
                };
                topics.fresh.insert(key.clone());
                self.publish(&key, Frame::Stale(reason.into()), 0, topics);
            }
        }
        Ok(())
    }

    /// Whether a new snapshot of the topic was, or is about to be, asked for.
    fn is_starting_over(&self, key: &TopicKey, topics: &Topics) -> bool {
        topics.fresh.contains(key)
            || self
                .pending
                .as_ref()
                .is_some_and(|pending| pending.refreshed.contains(key))
    }

    fn acknowledge(&mut self, ack: SubscriptionAck) -> Result<(), Lost> {
        let pending = self
            .pending
            .take_if(|pending| pending.request_id == ack.request_id)
            .ok_or(PROTOCOL)?;
        if ack.subscription_revision <= self.revision {
            return Err(PROTOCOL);
        }
        self.revision = ack.subscription_revision;
        self.committed = pending.topics;
        self.tracks
            .retain(|key, _| self.committed.contains(key) && !pending.refreshed.contains(key));
        for key in pending.refreshed {
            self.tracks.insert(
                key,
                Track {
                    awaiting: true,
                    ..Track::default()
                },
            );
        }
        Ok(())
    }

    fn refuse(&mut self, refusal: Refusal, topics: &mut Topics) {
        let Some(key) = topic_key(&refusal.topic, refusal.scope) else {
            return;
        };
        let ended = || {
            Closed::Ended(format!(
                "Refact refused {} ({})",
                refusal.topic, refusal.code
            ))
        };
        if let Some(request_id) = refusal.request_id {
            // The control as a whole was refused, so nothing it asked for happened.
            if let Some(pending) = self
                .pending
                .take_if(|pending| pending.request_id == request_id)
            {
                topics.fresh.extend(
                    pending
                        .refreshed
                        .into_iter()
                        .filter(|key| topics.mailboxes.contains_key(key)),
                );
                topics.close(&key, ended());
            }
            return;
        }
        if self.is_starting_over(&key, topics) {
            return;
        }
        match refusal.code.as_str() {
            "unavailable" => {
                self.tracks.insert(key.clone(), Track::default());
                let reason = "Refact's engine is not available";
                self.publish(&key, Frame::Stale(reason.into()), 0, topics);
            }
            "not_found" => topics.close(&key, Closed::NotFound),
            _ => {
                self.committed.remove(&key);
                topics.close(&key, ended());
            }
        }
    }
}

enum Step {
    Nothing,
    Publish(Frame, usize),
    Lost(&'static str),
}

const BROKEN_SNAPSHOT: Step = Step::Lost("A snapshot arrived incomplete");

impl Track {
    /// Whether a snapshot at `cursor` is no newer than what was published.
    fn has(&self, cursor: &Cursor) -> bool {
        !self.awaiting
            && self
                .cursor
                .as_ref()
                .is_some_and(|last| last.epoch == cursor.epoch && cursor.seq <= last.seq)
    }

    fn publish_snapshot(&mut self, cursor: Cursor, value: Value, bytes: usize) -> Step {
        *self = Track {
            cursor: Some(cursor),
            ..Track::default()
        };
        Step::Publish(Frame::Snapshot(value), bytes)
    }

    fn advance(&mut self, kind: &str, cursor: Cursor, payload: Value, bytes: usize) -> Step {
        match kind {
            "snapshot" if self.has(&cursor) => Step::Nothing,
            "snapshot" => self.publish_snapshot(cursor, payload, bytes),
            "snapshot_begin" => {
                let begin = if self.has(&cursor) {
                    None
                } else {
                    match serde_json::from_value::<SnapshotBegin>(payload) {
                        Ok(begin)
                            if begin.chunk_count > 0
                                && (1..=MAX_SNAPSHOT_BYTES).contains(&begin.byte_length) =>
                        {
                            Some(begin)
                        }
                        _ => return BROKEN_SNAPSHOT,
                    }
                };
                self.chunks = Some(Chunks {
                    cursor,
                    begin,
                    next: 0,
                    bytes: Vec::new(),
                });
                Step::Nothing
            }
            "snapshot_chunk" => {
                let fits = self
                    .chunks
                    .as_mut()
                    .is_some_and(|chunks| chunks.cursor == cursor && chunks.add(payload));
                if fits {
                    Step::Nothing
                } else {
                    BROKEN_SNAPSHOT
                }
            }
            "snapshot_end" => {
                let Some(chunks) = self.chunks.take().filter(|chunks| chunks.cursor == cursor)
                else {
                    return BROKEN_SNAPSHOT;
                };
                if chunks.begin.is_none() {
                    return Step::Nothing;
                }
                match chunks.finish(payload) {
                    Some((value, bytes)) => self.publish_snapshot(cursor, value, bytes),
                    None => BROKEN_SNAPSHOT,
                }
            }
            "delta" if self.awaiting => Step::Nothing,
            "delta" => match &mut self.cursor {
                Some(last) if last.epoch == cursor.epoch && cursor.seq <= last.seq => Step::Nothing,
                Some(last)
                    if self.chunks.is_none()
                        && last.epoch == cursor.epoch
                        && last.seq.0.checked_add(1) == Some(cursor.seq.0) =>
                {
                    *last = cursor;
                    Step::Publish(Frame::Delta(payload), bytes)
                }
                _ => Step::Lost("Updates of Refact's engine were lost"),
            },
            "unavailable" => {
                *self = Track::default();
                Step::Publish(Frame::Stale("Refact's engine is not available".into()), 0)
            }
            _ => Step::Lost("Updates of Refact's engine were lost"),
        }
    }
}

impl Chunks {
    fn add(&mut self, payload: Value) -> bool {
        let Some(begin) = &self.begin else {
            return true;
        };
        let Ok(chunk) = serde_json::from_value::<SnapshotChunk>(payload) else {
            return false;
        };
        let Ok(bytes) = STANDARD.decode(chunk.data) else {
            return false;
        };
        if chunk.index != self.next
            || self.next >= begin.chunk_count
            || self.bytes.len() + bytes.len() > begin.byte_length
        {
            return false;
        }
        self.next += 1;
        self.bytes.extend_from_slice(&bytes);
        true
    }

    fn finish(self, payload: Value) -> Option<(Value, usize)> {
        let begin = self.begin?;
        let end: SnapshotEnd = serde_json::from_value(payload).ok()?;
        if end.chunk_count != begin.chunk_count
            || self.next != begin.chunk_count
            || self.bytes.len() != begin.byte_length
        {
            return None;
        }
        Some((serde_json::from_slice(&self.bytes).ok()?, self.bytes.len()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use axum::extract::State;
    use axum::http::{header, HeaderMap, StatusCode};
    use axum::response::sse::{Event, Sse};
    use axum::response::{IntoResponse, Response};
    use axum::routing::{get, post};
    use refact_acp::backend::Topic as Name;
    use serde_json::json;
    use tokio::sync::{mpsc, oneshot};
    use tokio_util::task::AbortOnDropHandle;

    const PROJECT: &str = "project";
    const WAIT: Duration = Duration::from_secs(10);

    type Control = (ControlRequest, oneshot::Sender<u16>);

    /// A daemon that does what the test says.
    struct Script {
        endpoint: Endpoint,
        connections: mpsc::UnboundedReceiver<Connection>,
        _server: AbortOnDropHandle<()>,
    }

    #[derive(Clone)]
    struct Server {
        token: String,
        connections: mpsc::UnboundedSender<Connection>,
        controls: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<Control>>>>,
    }

    struct Connection {
        id: String,
        revision: u64,
        out: mpsc::UnboundedSender<Value>,
        controls: mpsc::UnboundedReceiver<Control>,
    }

    fn authorized(server: &Server, headers: &HeaderMap) -> bool {
        headers
            .get(header::AUTHORIZATION)
            .is_some_and(|value| value.as_bytes() == format!("Bearer {}", server.token).as_bytes())
    }

    async fn open(State(server): State<Server>, headers: HeaderMap) -> Response {
        if !authorized(&server, &headers) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let id = uuid::Uuid::new_v4().to_string();
        let (out, mut records) = mpsc::unbounded_channel::<Value>();
        let (controls, requests) = mpsc::unbounded_channel();
        server.controls.lock().insert(id.clone(), controls);
        let connection = Connection {
            id,
            revision: 0,
            out,
            controls: requests,
        };
        if server.connections.send(connection).is_err() {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        Sse::new(async_stream::stream! {
            while let Some(record) = records.recv().await {
                yield Ok::<_, std::convert::Infallible>(Event::default().data(record.to_string()));
            }
        })
        .into_response()
    }

    async fn control(
        State(server): State<Server>,
        headers: HeaderMap,
        axum::Json(request): axum::Json<ControlRequest>,
    ) -> StatusCode {
        assert!(authorized(&server, &headers));
        let controls = server.controls.lock().get(&request.connection_id).cloned();
        let (reply, status) = oneshot::channel();
        if controls.is_none_or(|controls| controls.send((request, reply)).is_err()) {
            return StatusCode::NOT_FOUND;
        }
        status
            .await
            .map_or(StatusCode::GONE, |code| StatusCode::from_u16(code).unwrap())
    }

    impl Script {
        fn start(token: &str) -> Self {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let (opened, connections) = mpsc::unbounded_channel();
            let app = axum::Router::new()
                .route("/p/project/v1/event-bus", get(open))
                .route("/p/project/v1/event-bus/control", post(control))
                .with_state(Server {
                    token: token.into(),
                    connections: opened,
                    controls: Arc::default(),
                });
            let server = axum::Server::from_tcp(listener)
                .unwrap()
                .serve(app.into_make_service());
            Self {
                endpoint: Endpoint {
                    base_url,
                    token: Some(token.into()),
                    launch_nonce: Some("nonce".into()),
                },
                connections,
                _server: AbortOnDropHandle::new(tokio::spawn(async move {
                    let _ = server.await;
                })),
            }
        }

        fn client(&self) -> BusClient {
            client(self.discover())
        }

        fn discover(&self) -> Discover {
            let endpoint = self.endpoint.clone();
            Arc::new(move || {
                let endpoint = endpoint.clone();
                async move { Ok(endpoint) }.boxed()
            })
        }

        async fn accept(&mut self) -> Connection {
            self.accept_with_deadline(45_000).await
        }

        async fn accept_with_deadline(&mut self, heartbeat_deadline_ms: u64) -> Connection {
            let connection = within(self.connections.recv()).await.unwrap();
            connection.bus(
                "hello",
                json!({
                    "connection_id": connection.id,
                    "identity": {"kind": "daemon", "instance_id": "i", "launch_nonce": "nonce", "project_id": PROJECT},
                    "heartbeat_interval_ms": 15_000,
                    "heartbeat_deadline_ms": heartbeat_deadline_ms,
                }),
            );
            connection
        }
    }

    impl Connection {
        fn bus(&self, kind: &str, payload: Value) {
            self.out
                .send(json!({"v": 1, "topic": "_bus", "type": kind, "payload": payload}))
                .unwrap();
        }

        async fn control(&mut self) -> Control {
            within(self.controls.recv()).await.unwrap()
        }

        /// Acknowledges the next control and returns its topics: all of them, and those to reset.
        async fn acknowledge(&mut self) -> (Option<Vec<String>>, Vec<String>) {
            let (request, reply) = self.control().await;
            self.revision += 1;
            self.bus(
                "subscription_ack",
                json!({"request_id": request.request_id, "subscription_revision": self.revision}),
            );
            reply.send(200).unwrap();
            let chat = |scope: Scope| match scope {
                Scope::Project {
                    chat_id, ..
                } => chat_id.unwrap_or_else(|| PROJECT.into()),
                other => panic!("{other:?}"),
            };
            (
                request.replace.map(|topics| {
                    topics
                        .into_iter()
                        .map(|interest| chat(interest.scope))
                        .collect()
                }),
                request
                    .reset
                    .into_iter()
                    .flatten()
                    .map(|key| chat(key.scope))
                    .collect(),
            )
        }

        fn data(&self, chat: &str, kind: &str, epoch: &str, seq: u64, payload: Value) {
            let (topic, scope) = if chat == PROJECT {
                (
                    "history.list",
                    json!({"kind": "project", "project_id": PROJECT}),
                )
            } else {
                let scope = json!({"kind": "project", "project_id": PROJECT, "chat_id": chat});
                ("chat.thread", scope)
            };
            self.out
                .send(json!({
                    "v": 1, "topic": topic, "scope": scope,
                    "epoch": epoch, "seq": seq.to_string(),
                    "subscription_revision": self.revision, "type": kind, "payload": payload,
                }))
                .unwrap();
        }

        fn topic_error(&self, chat: &str, code: &str, request_id: Option<u64>) {
            let mut payload = json!({
                "topic": "chat.thread", "code": code,
                "scope": {"kind": "project", "project_id": PROJECT, "chat_id": chat},
            });
            if let Some(id) = request_id {
                payload["request_id"] = id.into();
            }
            self.bus("topic_error", payload);
        }
    }

    fn client(discover: Discover) -> BusClient {
        stoppable(discover, Arc::new(|| std::future::pending().boxed()))
    }

    fn stoppable(discover: Discover, until_stopped: UntilStopped) -> BusClient {
        BusClient::new(
            PROJECT.into(),
            reqwest::Client::builder().no_proxy().build().unwrap(),
            discover,
            until_stopped,
        )
    }

    async fn within<F: std::future::Future>(future: F) -> F::Output {
        tokio::time::timeout(WAIT, future).await.expect("timed out")
    }

    async fn next(subscription: &mut Subscription) -> Frame {
        within(subscription.next()).await.expect("the stream ended")
    }

    async fn stale(subscription: &mut Subscription) {
        let frame = next(subscription).await;
        assert!(matches!(frame, Frame::Stale(_)), "{frame:?}");
    }

    fn chat(id: &str) -> Name {
        Name::chat("chat.thread", id)
    }

    fn snapshot(value: Value) -> Frame {
        Frame::Snapshot(value)
    }

    fn delta(value: Value) -> Frame {
        Frame::Delta(value)
    }

    fn some(chats: &[&str]) -> Option<Vec<String>> {
        Some(chats.iter().map(|chat| chat.to_string()).collect())
    }

    #[tokio::test]
    async fn topics_share_one_connection_that_ends_with_the_last_subscription() {
        let mut script = Script::start("token");
        let bus = script.client();
        let mut a = bus.subscribe(chat("a"));
        let mut connection = script.accept().await;
        assert_eq!(connection.acknowledge().await, (some(&["a"]), vec![]));
        connection.data("a", "snapshot", "e", 4, json!("a4"));
        connection.data("a", "delta", "e", 5, json!("a5"));
        assert_eq!(next(&mut a).await, snapshot(json!("a4")));
        assert_eq!(next(&mut a).await, delta(json!("a5")));

        let mut b = bus.subscribe(chat("b"));
        assert_eq!(connection.acknowledge().await, (some(&["a", "b"]), vec![]));
        connection.data("b", "snapshot", "f", 0, json!("b0"));
        connection.data("a", "delta", "e", 6, json!("a6"));
        assert_eq!(next(&mut b).await, snapshot(json!("b0")));
        assert_eq!(next(&mut a).await, delta(json!("a6")));

        drop(a);
        assert_eq!(connection.acknowledge().await, (some(&["b"]), vec![]));
        assert!(bus.is_connected());
        drop(b);
        within(connection.out.closed()).await;
        assert!(!bus.is_connected());
        assert!(script.connections.try_recv().is_err(), "one connection");
    }

    #[tokio::test]
    async fn a_second_subscriber_of_a_topic_gets_its_own_snapshot() {
        let mut script = Script::start("token");
        let bus = script.client();
        let mut first = bus.subscribe(chat("a"));
        let mut connection = script.accept().await;
        connection.acknowledge().await;
        connection.data("a", "snapshot", "e", 1, json!(1));
        assert_eq!(next(&mut first).await, snapshot(json!(1)));

        let mut second = bus.subscribe(chat("a"));
        assert_eq!(connection.acknowledge().await, (None, vec!["a".into()]));
        connection.data("a", "snapshot", "e", 1, json!(1));
        connection.data("a", "delta", "e", 2, json!(2));
        for subscription in [&mut first, &mut second] {
            assert_eq!(next(subscription).await, snapshot(json!(1)));
            assert_eq!(next(subscription).await, delta(json!(2)));
        }
    }

    #[tokio::test]
    async fn every_kind_of_loss_is_stale_until_a_new_snapshot() {
        for (kind, epoch, seq) in [
            ("gap", "e", 1),
            ("delta", "e", 3),
            ("delta", "other", 2),
            ("something_new", "e", 2),
        ] {
            let mut script = Script::start("token");
            let mut a = script.client().subscribe(chat("a"));
            let mut connection = script.accept().await;
            connection.acknowledge().await;
            connection.data("a", "snapshot", "e", 1, json!("old"));
            assert_eq!(next(&mut a).await, snapshot(json!("old")));

            connection.data("a", kind, epoch, seq, json!({"reason": "source_lag"}));
            stale(&mut a).await;
            connection.data("a", "delta", epoch, seq + 1, json!("too early"));
            assert_eq!(connection.acknowledge().await, (None, vec!["a".into()]));
            connection.data("a", "delta", epoch, seq + 2, json!("still too early"));
            connection.data("a", "snapshot", epoch, seq + 2, json!("new"));
            connection.data("a", "delta", epoch, seq + 2, json!("known"));
            connection.data("a", "delta", epoch, seq + 3, json!("next"));
            assert_eq!(next(&mut a).await, snapshot(json!("new")), "{kind}");
            assert_eq!(next(&mut a).await, delta(json!("next")), "{kind}");
        }
    }

    #[tokio::test]
    async fn an_unavailable_topic_is_stale_and_goes_on_with_the_next_snapshot() {
        let mut script = Script::start("token");
        let mut a = script.client().subscribe(chat("a"));
        let mut connection = script.accept().await;
        connection.acknowledge().await;
        connection.data(
            "a",
            "unavailable",
            "absent",
            0,
            json!({"code": "unavailable"}),
        );
        connection.topic_error("a", "unavailable", None);
        stale(&mut a).await;
        connection.data("a", "snapshot", "e", 1, json!(1));
        assert_eq!(next(&mut a).await, snapshot(json!(1)));
    }

    #[tokio::test]
    async fn a_project_that_the_user_stops_ends_its_chats_and_a_lost_engine_does_not() {
        let mut script = Script::start("token");
        let (stop, stopped) = watch::channel(false);
        let until_stopped: UntilStopped = Arc::new(move || {
            let mut stopped = stopped.clone();
            async move {
                stopped.wait_for(|stopped| *stopped).await.unwrap();
                "You stopped it".to_owned()
            }
            .boxed()
        });
        let bus = stoppable(script.discover(), until_stopped);
        let mut a = bus.subscribe(chat("a"));
        let mut list = bus.subscribe(Name::project("history.list"));
        let mut connection = script.accept().await;
        connection.acknowledge().await;
        connection.data(PROJECT, "snapshot", "e", 1, json!("list"));
        assert_eq!(next(&mut list).await, snapshot(json!("list")));
        connection.topic_error("a", "unavailable", None);
        stale(&mut a).await;
        connection.data("a", "snapshot", "e", 1, json!("back"));
        assert_eq!(next(&mut a).await, snapshot(json!("back")));

        connection.topic_error("a", "unavailable", None);
        stale(&mut a).await;
        stop.send(true).unwrap();
        let ended = |reason: &str| Frame::Closed(Closed::Ended(reason.into()));
        assert_eq!(next(&mut a).await, ended("You stopped it"));
        assert_eq!(connection.acknowledge().await.0, some(&[PROJECT]));
        connection.data(PROJECT, "delta", "e", 2, json!("on"));
        assert_eq!(next(&mut list).await, delta(json!("on")));

        let mut again = bus.subscribe(chat("a"));
        connection.acknowledge().await;
        connection.topic_error("a", "unavailable", None);
        stale(&mut again).await;
        assert_eq!(next(&mut again).await, ended("You stopped it"));
    }

    fn send_chunk(connection: &Connection, chat: &str, seq: u64, index: usize, bytes: &[u8]) {
        let data = STANDARD.encode(bytes);
        connection.data(
            chat,
            "snapshot_chunk",
            "e",
            seq,
            json!({"index": index, "data": data}),
        );
    }

    #[tokio::test]
    async fn chunked_snapshots_of_different_topics_interleave_and_fail_alone() {
        let mut script = Script::start("token");
        let bus = script.client();
        let mut a = bus.subscribe(chat("a"));
        let mut b = bus.subscribe(chat("b"));
        let mut connection = script.accept().await;
        assert_eq!(connection.acknowledge().await.0, some(&["a", "b"]));
        let text = json!({"text": "ä".repeat(50)}).to_string().into_bytes();
        let begin = json!({"encoding": "base64-json", "byte_length": text.len(), "chunk_count": 2});
        connection.data("a", "snapshot_begin", "e", 7, begin.clone());
        connection.data("b", "snapshot_begin", "e", 9, begin.clone());
        // An odd cut splits a character.
        send_chunk(&connection, "a", 7, 0, &text[..12]);
        send_chunk(&connection, "b", 9, 0, &text[..12]);
        send_chunk(&connection, "b", 9, 0, &text[..12]);
        send_chunk(&connection, "a", 7, 1, &text[12..]);
        connection.data("a", "snapshot_end", "e", 7, json!({"chunk_count": 2}));
        connection.data("a", "delta", "e", 8, json!("next"));

        assert_eq!(
            next(&mut a).await,
            snapshot(serde_json::from_slice(&text).unwrap())
        );
        assert_eq!(next(&mut a).await, delta(json!("next")));
        stale(&mut b).await;
        assert_eq!(connection.acknowledge().await, (None, vec!["b".into()]));
        connection.data("b", "snapshot", "e", 10, json!("b"));
        assert_eq!(next(&mut b).await, snapshot(json!("b")));
    }

    #[tokio::test]
    async fn a_topic_error_ends_one_topic_and_a_new_subscription_starts_over() {
        let mut script = Script::start("token");
        let bus = script.client();
        let mut a = bus.subscribe(chat("a"));
        let mut b = bus.subscribe(chat("b"));
        let mut connection = script.accept().await;
        connection.acknowledge().await;
        connection.data("b", "snapshot", "e", 1, json!(1));
        connection.topic_error("a", "not_found", None);
        assert_eq!(next(&mut a).await, Frame::Closed(Closed::NotFound));
        assert_eq!(within(a.next()).await, None);
        assert_eq!(connection.acknowledge().await, (some(&["b"]), vec![]));

        let mut again = bus.subscribe(chat("a"));
        let (request, reply) = connection.control().await;
        assert_eq!(request.replace.map(|topics| topics.len()), Some(2));
        // This one was on its way before the chat was opened.
        connection.topic_error("a", "not_found", None);
        connection.revision += 1;
        connection.bus(
            "subscription_ack",
            json!({"request_id": request.request_id, "subscription_revision": connection.revision}),
        );
        reply.send(200).unwrap();
        connection.data("a", "snapshot", "e", 5, json!(5));
        connection.data("b", "delta", "e", 2, json!(2));
        assert_eq!(next(&mut again).await, snapshot(json!(5)));
        assert_eq!(next(&mut b).await, snapshot(json!(1)));
        assert_eq!(next(&mut b).await, delta(json!(2)));

        connection.topic_error("b", "revoked", None);
        assert!(matches!(
            next(&mut b).await,
            Frame::Closed(Closed::Ended(_))
        ));
        connection.data("a", "delta", "e", 6, json!(6));
        assert_eq!(next(&mut again).await, delta(json!(6)));
    }

    #[tokio::test]
    async fn a_refused_topic_does_not_take_the_others_with_it() {
        let mut script = Script::start("token");
        let bus = script.client();
        let mut a = bus.subscribe(chat("a"));
        let mut b = bus.subscribe(chat("b"));
        let mut connection = script.accept().await;
        let (request, reply) = connection.control().await;
        connection.topic_error("a", "invalid_scope", Some(request.request_id));
        reply.send(400).unwrap();
        assert!(matches!(
            next(&mut a).await,
            Frame::Closed(Closed::Ended(_))
        ));
        assert_eq!(connection.acknowledge().await, (some(&["b"]), vec![]));
        connection.data("b", "snapshot", "e", 1, json!(1));
        assert_eq!(next(&mut b).await, snapshot(json!(1)));
    }

    #[tokio::test]
    async fn a_slow_subscriber_neither_stalls_the_others_nor_grows_without_bound() {
        let mut script = Script::start("token");
        let bus = script.client();
        let mut slow = bus.subscribe(chat("slow"));
        let mut quick = bus.subscribe(chat("quick"));
        let mut connection = script.accept().await;
        connection.acknowledge().await;
        for chat in ["quick", "slow"] {
            connection.data(chat, "snapshot", "e", 0, json!(0));
        }
        let sent = MAX_WAITING_FRAMES as u64 + 10;
        for seq in 1..=sent {
            connection.data("slow", "delta", "e", seq, json!(seq));
        }
        connection.data("quick", "delta", "e", 1, json!(1));
        assert_eq!(next(&mut quick).await, snapshot(json!(0)));
        assert_eq!(next(&mut quick).await, delta(json!(1)));

        // Everything it had not read is gone, and it says so.
        stale(&mut slow).await;
        assert_eq!(connection.acknowledge().await, (None, vec!["slow".into()]));
        connection.data("slow", "snapshot", "e", sent, json!("all"));
        assert_eq!(next(&mut slow).await, snapshot(json!("all")));
    }

    #[tokio::test]
    async fn a_silent_connection_is_replaced() {
        let mut script = Script::start("token");
        let mut a = script.client().subscribe(chat("a"));
        let mut silent = script.accept_with_deadline(1_000).await;
        silent.acknowledge().await;
        silent.data("a", "snapshot", "e", 1, json!(1));
        assert_eq!(next(&mut a).await, snapshot(json!(1)));
        stale(&mut a).await;
        within(silent.out.closed()).await;

        let mut connection = script.accept().await;
        assert_eq!(connection.acknowledge().await, (some(&["a"]), vec![]));
        connection.data("a", "snapshot", "e", 1, json!("same place"));
        assert_eq!(next(&mut a).await, snapshot(json!("same place")));
    }

    #[tokio::test]
    async fn a_restarted_daemon_is_found_at_its_new_port_with_its_new_token() {
        let mut old = Script::start("old");
        let mut new = Script::start("new");
        let endpoint = Arc::new(Mutex::new(old.endpoint.clone()));
        let known = endpoint.clone();
        let bus = client(Arc::new(move || {
            let endpoint = known.lock().clone();
            async move { Ok(endpoint) }.boxed()
        }));
        let mut a = bus.subscribe(chat("a"));
        let mut connection = old.accept().await;
        connection.acknowledge().await;
        connection.data("a", "snapshot", "e", 1, json!(1));
        assert_eq!(next(&mut a).await, snapshot(json!(1)));

        *endpoint.lock() = new.endpoint.clone();
        connection.bus("closing", json!({"code": "shutdown"}));
        stale(&mut a).await;
        let mut connection = new.accept().await;
        connection.acknowledge().await;
        connection.data("a", "snapshot", "e2", 0, json!(2));
        assert_eq!(next(&mut a).await, snapshot(json!(2)));
    }

    #[tokio::test]
    async fn a_forgotten_project_ends_its_topics() {
        let script = Script::start("token");
        let endpoint = Endpoint {
            base_url: format!("{}/gone", script.endpoint.base_url),
            ..script.endpoint.clone()
        };
        let bus = client(Arc::new(move || {
            let endpoint = endpoint.clone();
            async move { Ok(endpoint) }.boxed()
        }));
        let mut a = bus.subscribe(chat("a"));
        assert!(matches!(
            next(&mut a).await,
            Frame::Closed(Closed::Ended(_))
        ));
        assert_eq!(within(a.next()).await, None);
    }

    #[tokio::test]
    async fn topics_beyond_the_limit_are_refused_and_records_of_newer_versions_ignored() {
        let mut script = Script::start("token");
        let bus = script.client();
        let mut open: Vec<Subscription> = (0..MAX_TOPICS)
            .map(|index| bus.subscribe(chat(&format!("{index:03}"))))
            .collect();
        let mut refused = bus.subscribe(chat("one-more"));
        let Frame::Closed(Closed::Ended(reason)) = next(&mut refused).await else {
            panic!("expected a refusal");
        };
        assert!(reason.contains("128"), "{reason}");
        let mut unknown = bus.subscribe(Name::project("no.such.topic"));
        assert!(matches!(
            next(&mut unknown).await,
            Frame::Closed(Closed::Ended(_))
        ));

        let mut connection = script.accept().await;
        assert_eq!(connection.acknowledge().await.0.unwrap().len(), MAX_TOPICS);
        connection.bus("invented_later", json!({"a": 1}));
        connection
            .out
            .send(json!({"v": 1, "topic": "invented.later", "type": "snapshot", "subscription_revision": 1}))
            .unwrap();
        connection.data("000", "snapshot", "e", 1, json!(1));
        assert_eq!(next(&mut open[0]).await, snapshot(json!(1)));
    }
}
