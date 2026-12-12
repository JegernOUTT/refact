use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::sync::mpsc::Sender;
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};
use std::cell::Cell;
use std::marker::PhantomData;
use std::rc::Rc;

use anyhow::Result;

use thiserror::Error;

use log::{error, info, trace, warn};
use url::Url;
use waiting_call_registry::{ReplyWaker, WaitingCallRegistry};
use web_socket_connection::WebSocketConnection;

use crate::protocol::cdp::{Target, types::Event, types::Method};

use crate::types::{CallId, Message, parse_raw_message, parse_response};

mod waiting_call_registry;
mod web_socket_connection;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionId(String);

#[derive(Debug)]
pub enum MethodDestination {
    Target(SessionId),
    Browser,
}

impl SessionId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for SessionId {
    fn from(session_id: String) -> Self {
        Self(session_id)
    }
}

#[derive(Debug, Eq, PartialEq, Hash)]
enum ListenerId {
    SessionId(SessionId),
    Browser,
}

#[derive(Debug)]
pub(crate) struct TargetEvent {
    pub(crate) session_id: Option<String>,
    pub(crate) event: Event,
}

#[derive(Debug)]
enum Listener {
    Legacy(Sender<Event>),
    Routed(Sender<TargetEvent>),
}

type Listeners = Arc<Mutex<HashMap<ListenerId, Listener>>>;

#[derive(Debug)]
pub struct Transport {
    web_socket_connection: Arc<WebSocketConnection>,
    waiting_call_registry: Arc<WaitingCallRegistry>,
    listeners: Listeners,
    open: Arc<AtomicBool>,
    call_id_counter: Arc<AtomicU32>,
    loop_shutdown_tx: Mutex<mpsc::SyncSender<()>>,
    command_timeout: Mutex<Duration>,
    incoming_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    ws_url: Url,
    command_dispatch: Arc<CommandDispatchRecorder>,
}

#[derive(Debug, Error)]
#[error("Unable to make method calls because underlying connection is closed")]
pub struct ConnectionClosed {}

/// A command may have reached Chrome before its response deadline expired. Never replay it.
#[derive(Debug, Error)]
#[error("CDP command deadline exceeded: {method} (effect_unknown={effect_unknown})")]
pub struct CommandTimeout {
    pub method: &'static str,
    pub effect_unknown: bool,
}

thread_local! {
    static COMMAND_DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
    static OUTER_COMMAND_DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
    static LOCAL_COMMAND_DEADLINE: Cell<bool> = const { Cell::new(false) };
}

/// Request-scoped deadline for synchronous CDP work on this thread. Nested guards only shorten it.
pub struct CommandDeadlineGuard {
    previous: Option<Instant>,
    previous_local: bool,
    _not_send: PhantomData<Rc<()>>,
}
impl CommandDeadlineGuard {
    /// Absolute request deadline on this thread, if installed. Does not start a new budget.
    pub fn current_deadline() -> Option<Instant> {
        COMMAND_DEADLINE.with(Cell::get)
    }

    pub fn new(deadline: Instant) -> Self {
        let previous = COMMAND_DEADLINE
            .with(|d| d.replace(Some(d.get().map_or(deadline, |p| p.min(deadline)))));
        if previous.is_none() {
            OUTER_COMMAND_DEADLINE.with(|outer| outer.set(Some(deadline)));
        }
        let previous_local = LOCAL_COMMAND_DEADLINE.with(Cell::get);
        Self {
            previous,
            previous_local,
            _not_send: PhantomData,
        }
    }

    pub fn local(deadline: Instant) -> Self {
        let guard = Self::new(deadline);
        if guard.previous.is_none() {
            LOCAL_COMMAND_DEADLINE.with(|local| local.set(true));
        }
        guard
    }

    pub fn deadline_is_local() -> bool {
        LOCAL_COMMAND_DEADLINE.with(Cell::get)
            || matches!(
                (Self::current_deadline(), OUTER_COMMAND_DEADLINE.with(Cell::get)),
                (Some(effective), Some(outer)) if effective < outer
            )
    }
}
impl Drop for CommandDeadlineGuard {
    fn drop(&mut self) {
        COMMAND_DEADLINE.with(|d| d.set(self.previous));
        LOCAL_COMMAND_DEADLINE.with(|local| local.set(self.previous_local));
        if self.previous.is_none() {
            OUTER_COMMAND_DEADLINE.with(|outer| outer.set(None));
        }
    }
}

thread_local! { static TRANSPORT_FAILURES: Cell<u64> = const { Cell::new(0) }; }

/// Outer command timeouts and closed connections witnessed on this thread.
pub fn transport_failures_on_this_thread() -> u64 {
    TRANSPORT_FAILURES.with(Cell::get)
}

fn scoped_command_deadline(default_deadline: Instant) -> (Instant, bool) {
    match CommandDeadlineGuard::current_deadline() {
        Some(guard) if guard < default_deadline => {
            (guard, CommandDeadlineGuard::deadline_is_local())
        }
        _ => (default_deadline, false),
    }
}

fn attribute_transport_failure(error: anyhow::Error, local: bool) -> anyhow::Error {
    if error.is::<ConnectionClosed>() || (error.is::<CommandTimeout>() && !local) {
        TRANSPORT_FAILURES.with(|count| count.set(count.get().saturating_add(1)));
    }
    error
}

struct PendingResponse {
    registry: Arc<WaitingCallRegistry>,
    call_id: CallId,
    receiver: Receiver<Result<crate::types::Response>>,
}

impl PendingResponse {
    #[cfg(test)]
    fn new(registry: &Arc<WaitingCallRegistry>, call_id: CallId) -> Self {
        Self::with_waker(registry, call_id, None)
    }

    fn with_waker(
        registry: &Arc<WaitingCallRegistry>,
        call_id: CallId,
        wake: Option<ReplyWaker>,
    ) -> Self {
        Self {
            registry: registry.clone(),
            call_id,
            receiver: registry.register_call_with_waker(call_id, wake),
        }
    }

    fn try_receive(&self) -> Option<Result<crate::types::Response>> {
        match self.receiver.try_recv() {
            Ok(response) => Some(response),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(ConnectionClosed {}.into())),
        }
    }

    fn wait(self, deadline: Instant, method: &'static str) -> Result<crate::types::Response> {
        match self
            .receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            Ok(response) => response,
            Err(RecvTimeoutError::Timeout) => Err(CommandTimeout {
                method,
                effect_unknown: true,
            }
            .into()),
            Err(RecvTimeoutError::Disconnected) => Err(ConnectionClosed {}.into()),
        }
    }
}

impl Drop for PendingResponse {
    fn drop(&mut self) {
        self.registry.unregister_call(self.call_id);
    }
}

enum TargetReply<T> {
    Pending(PendingResponse),
    Confirmed(T),
}

impl<T: serde::de::DeserializeOwned + std::fmt::Debug> TargetReply<T> {
    fn poll(&mut self) -> Result<()> {
        if let Self::Pending(pending) = self {
            if let Some(response) = pending.try_receive() {
                *self = Self::Confirmed(parse_response(response?)?);
            }
        }
        Ok(())
    }

    fn wait(self, deadline: Instant, method: &'static str) -> Result<T> {
        match self {
            Self::Pending(pending) => parse_response(pending.wait(deadline, method)?),
            Self::Confirmed(value) => Ok(value),
        }
    }
}

#[must_use = "poll or wait for the response to confirm the command's outcome"]
pub struct PendingTargetCall<C: Method> {
    outer: TargetReply<<Target::SendMessageToTarget as Method>::ReturnObject>,
    inner: TargetReply<C::ReturnObject>,
    deadline: Instant,
    local: bool,
}

#[must_use]
pub enum TargetCallPoll<C: Method> {
    Pending(PendingTargetCall<C>),
    Settled(Result<C::ReturnObject>),
}

impl<C: Method> PendingTargetCall<C> {
    /// A rejection settles immediately. Success requires both replies, in either order.
    pub fn poll(mut self) -> TargetCallPoll<C> {
        if let Err(error) = self.outer.poll().and_then(|()| self.inner.poll()) {
            return TargetCallPoll::Settled(Err(attribute_transport_failure(error, self.local)));
        }
        if matches!(self.outer, TargetReply::Confirmed(_))
            && matches!(self.inner, TargetReply::Confirmed(_))
        {
            return TargetCallPoll::Settled(self.wait());
        }
        TargetCallPoll::Pending(self)
    }

    pub fn wait(self) -> Result<C::ReturnObject> {
        let (deadline, tighter_local) = scoped_command_deadline(self.deadline);
        let local = tighter_local || (deadline == self.deadline && self.local);
        let inner = self.inner;
        self.outer
            .wait(deadline, C::NAME)
            .and_then(|_| inner.wait(deadline, C::NAME))
            .map_err(|error| attribute_transport_failure(error, local))
    }
}

/// Cloneable connection-generation cancellation. Closes only the CDP socket, not Chrome.
#[derive(Clone)]
pub struct CancellationHandle {
    open: Arc<AtomicBool>,
    registry: Arc<WaitingCallRegistry>,
    connection: Arc<WebSocketConnection>,
}
impl CancellationHandle {
    pub fn cancel(&self) {
        self.open.store(false, Ordering::SeqCst);
        self.registry.cancel_outstanding_method_calls();
        self.connection.interrupt();
    }
}

/// Fixed-cardinality, calling-thread telemetry. No method arguments or dynamic names retained.
#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct ProfileCounters {
    pub commands: u64,
    pub command_us: u64,
    pub send_us: u64,
    pub target_acks: u64,
    pub evaluate: u64,
    pub call_function: u64,
    pub input: u64,
    pub frame_tree: u64,
    pub layout_metrics: u64,
    pub other: u64,
    /// Inclusive command duration buckets: <=1,5,10,20,50,100,500ms, then overflow.
    pub latency_buckets: [u64; 8],
}
thread_local! {
    static PROFILE_COUNTERS: Cell<ProfileCounters> = const { Cell::new(ProfileCounters {
        commands: 0, command_us: 0, send_us: 0, target_acks: 0,
        evaluate: 0, call_function: 0, input: 0, frame_tree: 0, layout_metrics: 0, other: 0, latency_buckets: [0; 8],
    }) };
}
pub fn profiling_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("REFACT_BROWSER_PROFILE").is_some_and(|v| v == "1"))
}
pub fn profile_counters() -> ProfileCounters {
    PROFILE_COUNTERS.with(Cell::get)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CommandDispatchCounts {
    pub runtime: u64,
    pub frame_tree: u64,
    pub layout_metrics: u64,
    pub start_screencast: u64,
    pub input: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CommandDispatchSnapshot {
    pub before_publication: Option<CommandDispatchCounts>,
    pub total: CommandDispatchCounts,
}

#[derive(Debug, Default)]
struct CommandDispatchRecorder {
    armed: AtomicBool,
    recording: Mutex<Option<(SessionId, CommandDispatchSnapshot)>>,
}

/// Opt-in test receipt for one transport and one tab's first HTTP publication.
/// All calling threads share the counters; no command names, params or replies are kept.
pub struct CommandDispatchRecording(Arc<CommandDispatchRecorder>);

impl CommandDispatchRecording {
    pub fn snapshot(&self) -> CommandDispatchSnapshot {
        self.0.recording.lock().unwrap().as_ref().unwrap().1
    }
}

impl Drop for CommandDispatchRecording {
    fn drop(&mut self) {
        let mut recording = self.0.recording.lock().unwrap();
        *recording = None;
        self.0.armed.store(false, Ordering::Release);
    }
}

struct ProfileCommand(Option<Instant>);
impl ProfileCommand {
    fn new(method: &str) -> Self {
        if !profiling_enabled() {
            return Self(None);
        }
        PROFILE_COUNTERS.with(|cell| {
            let mut c = cell.get();
            c.commands = c.commands.saturating_add(1);
            match method {
                "Target.sendMessageToTarget" => c.target_acks = c.target_acks.saturating_add(1),
                "Runtime.evaluate" => c.evaluate = c.evaluate.saturating_add(1),
                "Runtime.callFunctionOn" => c.call_function = c.call_function.saturating_add(1),
                "Page.getFrameTree" => c.frame_tree = c.frame_tree.saturating_add(1),
                "Page.getLayoutMetrics" => c.layout_metrics = c.layout_metrics.saturating_add(1),
                "Input.dispatchMouseEvent"
                | "Input.dispatchKeyEvent"
                | "Input.insertText"
                | "Input.dispatchTouchEvent" => c.input = c.input.saturating_add(1),
                _ => c.other = c.other.saturating_add(1),
            }
            cell.set(c);
        });
        Self(Some(Instant::now()))
    }
}
impl Drop for ProfileCommand {
    fn drop(&mut self) {
        if let Some(start) = self.0 {
            PROFILE_COUNTERS.with(|cell| {
                let mut c = cell.get();
                let us = start.elapsed().as_micros();
                let bucket = [1000, 5000, 10000, 20000, 50000, 100000, 500000]
                    .iter()
                    .position(|bound| us <= *bound)
                    .unwrap_or(7);
                c.latency_buckets[bucket] = c.latency_buckets[bucket].saturating_add(1);
                c.command_us = c
                    .command_us
                    .saturating_add(start.elapsed().as_micros().min(u64::MAX as u128) as u64);
                cell.set(c);
            });
        }
    }
}

impl Transport {
    pub fn new(
        ws_url: Url,
        process_id: Option<u32>,
        idle_browser_timeout: Duration,
        root_cert: Option<Vec<u8>>,
    ) -> Result<Self> {
        let (messages_tx, messages_rx) = mpsc::channel();
        let web_socket_connection = Arc::new(WebSocketConnection::new(
            &ws_url,
            process_id,
            messages_tx,
            root_cert,
        )?);

        let waiting_call_registry = Arc::new(WaitingCallRegistry::new());

        let listeners = Arc::new(Mutex::new(HashMap::new()));

        let open = Arc::new(AtomicBool::new(true));

        let (shutdown_tx, shutdown_rx) = mpsc::sync_channel(100);

        let guarded_shutdown_tx = Mutex::new(shutdown_tx);

        let incoming_thread = Self::handle_incoming_messages(
            messages_rx,
            Arc::clone(&waiting_call_registry),
            Arc::clone(&listeners),
            Arc::clone(&open),
            Arc::clone(&web_socket_connection),
            shutdown_rx,
            process_id,
            idle_browser_timeout,
        );

        Ok(Self {
            web_socket_connection,
            waiting_call_registry,
            listeners,
            open,
            call_id_counter: Arc::new(AtomicU32::new(0)),
            loop_shutdown_tx: guarded_shutdown_tx,
            command_timeout: Mutex::new(Duration::from_secs(30)),
            incoming_thread: Mutex::new(Some(incoming_thread)),
            ws_url,
            command_dispatch: Arc::new(CommandDispatchRecorder::default()),
        })
    }

    /// Returns a number based on thread-safe unique counter, incrementing it so that the
    /// next CallId is different.
    pub fn unique_call_id(&self) -> CallId {
        self.call_id_counter.fetch_add(1, Ordering::SeqCst)
    }

    pub fn call_method<C>(
        &self,
        method: C,
        destination: MethodDestination,
    ) -> Result<C::ReturnObject>
    where
        C: Method + serde::Serialize,
    {
        let (deadline, local) = self.command_deadline();
        self.call_method_until(method, destination, deadline, local)
    }

    fn command_deadline(&self) -> (Instant, bool) {
        let default_deadline = Instant::now() + *self.command_timeout.lock().unwrap();
        scoped_command_deadline(default_deadline)
    }

    pub fn set_default_command_timeout(&self, timeout: Duration) -> Result<()> {
        anyhow::ensure!(
            !timeout.is_zero() && timeout <= Duration::from_secs(86_400),
            "command timeout must be in (0, 86400s]"
        );
        *self.command_timeout.lock().unwrap() = timeout;
        Ok(())
    }

    pub fn cancellation_handle(&self) -> CancellationHandle {
        CancellationHandle {
            open: self.open.clone(),
            registry: self.waiting_call_registry.clone(),
            connection: self.web_socket_connection.clone(),
        }
    }

    pub(crate) fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }

    pub fn ws_url(&self) -> &Url {
        &self.ws_url
    }

    pub(crate) fn record_command_dispatches(
        &self,
        session: &SessionId,
    ) -> CommandDispatchRecording {
        let mut recording = self.command_dispatch.recording.lock().unwrap();
        assert!(
            recording.is_none(),
            "only one dispatch recording per transport"
        );
        *recording = Some((session.clone(), CommandDispatchSnapshot::default()));
        self.command_dispatch.armed.store(true, Ordering::Release);
        CommandDispatchRecording(self.command_dispatch.clone())
    }

    pub(crate) fn seal_command_dispatch_recording(&self, session: &SessionId) {
        if !self.command_dispatch.armed.load(Ordering::Acquire) {
            return;
        }
        let mut recording = self.command_dispatch.recording.lock().unwrap();
        if let Some((armed_session, snapshot)) = recording.as_mut() {
            if armed_session == session && snapshot.before_publication.is_none() {
                snapshot.before_publication = Some(snapshot.total);
            }
        }
    }

    fn note_command_dispatch(&self, method: &str) {
        if self.command_dispatch.armed.load(Ordering::Acquire) {
            let mut recording = self.command_dispatch.recording.lock().unwrap();
            if let Some((_, snapshot)) = recording.as_mut() {
                let counts = &mut snapshot.total;
                let counter = match method {
                    "Page.getFrameTree" => Some(&mut counts.frame_tree),
                    "Page.getLayoutMetrics" => Some(&mut counts.layout_metrics),
                    "Page.startScreencast" => Some(&mut counts.start_screencast),
                    _ if method.starts_with("Runtime.") => Some(&mut counts.runtime),
                    _ if method.starts_with("Input.") => Some(&mut counts.input),
                    _ => None,
                };
                if let Some(counter) = counter {
                    *counter = counter.saturating_add(1);
                }
            }
        }
    }

    /// One absolute deadline includes queueing, sending, outer target ACK and inner response.
    pub fn call_method_with_deadline<C>(
        &self,
        method: C,
        destination: MethodDestination,
        deadline: Instant,
    ) -> Result<C::ReturnObject>
    where
        C: Method + serde::Serialize,
    {
        let (cutoff, local) = self.command_deadline();
        self.call_method_until(
            method,
            destination,
            deadline.min(cutoff),
            local && cutoff <= deadline,
        )
    }

    fn call_method_until<C>(
        &self,
        method: C,
        destination: MethodDestination,
        deadline: Instant,
        local: bool,
    ) -> Result<C::ReturnObject>
    where
        C: Method + serde::Serialize,
    {
        let _profile = ProfileCommand::new(C::NAME);
        let call_id = self.unique_call_id();
        let message_text = serde_json::to_string(&method.to_method_call(call_id))?;
        let response = self
            .call_serialized(
                call_id,
                message_text,
                destination,
                deadline,
                C::NAME,
                C::NAME,
            )
            .map_err(|error| attribute_transport_failure(error, local))?;
        parse_response::<C::ReturnObject>(response)
    }

    /// Calls a runtime-selected CDP method, using the flattened session wire format.
    /// Shares typed calls' deadline, cancellation, write bound and waiter cleanup.
    pub fn call_method_json(
        &self,
        method: &str,
        params: serde_json::Value,
        session: Option<&str>,
    ) -> Result<serde_json::Value> {
        let (deadline, local) = self.command_deadline();
        self.call_method_json_until(method, params, session, deadline, local)
    }

    /// [`Self::call_method_json`] bounded by one absolute deadline, combined with the active
    /// guard as in [`Self::call_method_with_deadline`]: nothing is sent once it has passed, and
    /// the explicit cutoff is never attributed to a nested local guard, so a timeout after
    /// sending stays a transport failure with an unknown effect.
    pub fn call_method_json_with_deadline(
        &self,
        method: &str,
        params: serde_json::Value,
        session: Option<&str>,
        deadline: Instant,
    ) -> Result<serde_json::Value> {
        let (cutoff, local) = self.command_deadline();
        self.call_method_json_until(
            method,
            params,
            session,
            deadline.min(cutoff),
            local && cutoff <= deadline,
        )
    }

    fn call_method_json_until(
        &self,
        method: &str,
        params: serde_json::Value,
        session: Option<&str>,
        deadline: Instant,
        local: bool,
    ) -> Result<serde_json::Value> {
        let _profile = ProfileCommand::new(method);
        let call_id = self.unique_call_id();
        let mut frame = serde_json::json!({"id": call_id, "method": method});
        if !params.is_null() {
            frame["params"] = params;
        }
        if let Some(session) = session {
            frame["sessionId"] = serde_json::Value::String(session.to_owned());
        }
        let response = self
            .call_serialized(
                call_id,
                serde_json::to_string(&frame)?,
                MethodDestination::Browser,
                deadline,
                "raw CDP",
                method,
            )
            .map_err(|error| attribute_transport_failure(error, local))?;
        if let Some(error) = response.error {
            return Err(error.into());
        }
        Ok(response.result.unwrap_or(serde_json::Value::Null))
    }

    fn call_serialized(
        &self,
        call_id: CallId,
        message_text: String,
        destination: MethodDestination,
        deadline: Instant,
        method_name: &'static str,
        dispatch_method: &str,
    ) -> Result<crate::types::Response> {
        if !self.open.load(Ordering::SeqCst) {
            return Err(ConnectionClosed {}.into());
        }
        if Instant::now() >= deadline {
            return Err(CommandTimeout {
                method: method_name,
                effect_unknown: false,
            }
            .into());
        }
        let response_rx = self.waiting_call_registry.register_call(call_id);
        // Covers shutdown racing registration; every exit removes this waiter exactly once.
        let result: Result<crate::types::Response> = (|| {
            if !self.open.load(Ordering::SeqCst) {
                return Err(ConnectionClosed {}.into());
            }
            self.note_command_dispatch(dispatch_method);
            match destination {
                MethodDestination::Target(session_id) => {
                    self.call_method_until(
                        Target::SendMessageToTarget {
                            target_id: None,
                            session_id: Some(session_id.0),
                            message: message_text,
                        },
                        MethodDestination::Browser,
                        deadline,
                        CommandDeadlineGuard::deadline_is_local()
                            && CommandDeadlineGuard::current_deadline() == Some(deadline),
                    )?;
                }
                MethodDestination::Browser => self
                    .web_socket_connection
                    .send_message(&message_text, deadline)?,
            }
            let response = match response_rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(response) => response?,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(CommandTimeout {
                        method: method_name,
                        effect_unknown: true,
                    }
                    .into());
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(ConnectionClosed {}.into()),
            };
            Ok(response)
        })();
        self.waiting_call_registry.unregister_call(call_id);
        result.map_err(|error| {
            if let Some(timeout) = error.downcast_ref::<CommandTimeout>() {
                CommandTimeout {
                    method: method_name,
                    effect_unknown: timeout.effect_unknown,
                }
                .into()
            } else {
                error
            }
        })
    }

    pub fn send_method_on_target<C>(
        &self,
        session_id: &SessionId,
        method: C,
    ) -> Result<PendingTargetCall<C>>
    where
        C: Method + serde::Serialize,
    {
        self.send_method_on_target_with_waker(session_id, method, None)
    }

    pub(super) fn send_method_on_target_with_waker<C>(
        &self,
        session_id: &SessionId,
        method: C,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<PendingTargetCall<C>>
    where
        C: Method + serde::Serialize,
    {
        let (deadline, local) = self.command_deadline();
        self.dispatch_on_target(session_id, method, deadline, local, wake)
            .map_err(|error| attribute_transport_failure(error, local))
    }

    fn dispatch_on_target<C>(
        &self,
        session_id: &SessionId,
        method: C,
        deadline: Instant,
        local: bool,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<PendingTargetCall<C>>
    where
        C: Method + serde::Serialize,
    {
        let _profile = ProfileCommand::new(C::NAME);
        if !self.open.load(Ordering::SeqCst) {
            return Err(ConnectionClosed {}.into());
        }
        if Instant::now() >= deadline {
            return Err(CommandTimeout {
                method: C::NAME,
                effect_unknown: false,
            }
            .into());
        }
        let inner_id = self.unique_call_id();
        let outer_id = self.unique_call_id();
        let message = serde_json::to_string(&method.to_method_call(inner_id))?;
        let message = serde_json::to_string(
            &Target::SendMessageToTarget {
                target_id: None,
                session_id: Some(session_id.0.clone()),
                message,
            }
            .to_method_call(outer_id),
        )?;
        let inner =
            PendingResponse::with_waker(&self.waiting_call_registry, inner_id, wake.clone());
        let outer = PendingResponse::with_waker(&self.waiting_call_registry, outer_id, wake);
        if !self.open.load(Ordering::SeqCst) {
            return Err(ConnectionClosed {}.into());
        }
        let _outer_profile = ProfileCommand::new(Target::SendMessageToTarget::NAME);
        self.note_command_dispatch(C::NAME);
        self.web_socket_connection
            .send_message(&message, deadline)
            .map_err(|error| {
                if let Some(timeout) = error.downcast_ref::<CommandTimeout>() {
                    CommandTimeout {
                        method: C::NAME,
                        effect_unknown: timeout.effect_unknown,
                    }
                    .into()
                } else {
                    error
                }
            })?;
        Ok(PendingTargetCall {
            outer: TargetReply::Pending(outer),
            inner: TargetReply::Pending(inner),
            deadline,
            local,
        })
    }

    pub fn call_method_on_target<C>(
        &self,
        session_id: SessionId,
        method: C,
    ) -> Result<C::ReturnObject>
    where
        C: Method + serde::Serialize,
    {
        // TODO: remove clone
        self.call_method(method, MethodDestination::Target(session_id))
    }

    pub fn call_method_on_browser<C>(&self, method: C) -> Result<C::ReturnObject>
    where
        C: Method + serde::Serialize,
    {
        self.call_method(method, MethodDestination::Browser)
    }

    pub fn listen_to_browser_events(&self) -> Receiver<Event> {
        let (events_tx, events_rx) = mpsc::channel();

        let mut listeners = self.listeners.lock().unwrap();
        listeners.insert(ListenerId::Browser, Listener::Legacy(events_tx));

        events_rx
    }

    pub fn listen_to_target_events(&self, session_id: SessionId) -> Receiver<Event> {
        let (events_tx, events_rx) = mpsc::channel();

        let mut listeners = self.listeners.lock().unwrap();
        listeners.insert(
            ListenerId::SessionId(session_id),
            Listener::Legacy(events_tx),
        );

        events_rx
    }

    pub(crate) fn listen_to_routed_target_events(
        &self,
        session_id: SessionId,
    ) -> Receiver<TargetEvent> {
        let (tx, rx) = mpsc::channel();
        self.listeners
            .lock()
            .unwrap()
            .insert(ListenerId::SessionId(session_id), Listener::Routed(tx));
        rx
    }

    pub(crate) fn call_method_on_child<C>(
        &self,
        parent: SessionId,
        child: &str,
        method: C,
    ) -> Result<C::ReturnObject>
    where
        C: Method + serde::Serialize,
    {
        let _profile = ProfileCommand::new(C::NAME);
        let (deadline, local) = self.command_deadline();
        let call_id = self.unique_call_id();
        let mut frame = serde_json::to_value(method.to_method_call(call_id))?;
        frame["sessionId"] = serde_json::Value::String(child.to_owned());
        let response = self
            .call_serialized(
                call_id,
                serde_json::to_string(&frame)?,
                MethodDestination::Target(parent),
                deadline,
                C::NAME,
                C::NAME,
            )
            .map_err(|error| attribute_transport_failure(error, local))?;
        parse_response::<C::ReturnObject>(response)
    }

    pub fn shutdown(&self) {
        self.cancellation_handle().cancel();
        let _ = self.loop_shutdown_tx.lock().unwrap().try_send(());
        self.web_socket_connection.shutdown();
        if let Some(thread) = self.incoming_thread.lock().unwrap().take() {
            let _ = thread.join();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_incoming_messages(
        messages_rx: Receiver<Message>,
        waiting_call_registry: Arc<WaitingCallRegistry>,
        listeners: Listeners,
        open: Arc<AtomicBool>,
        conn: Arc<WebSocketConnection>,
        shutdown_rx: Receiver<()>,
        process_id: Option<u32>,
        idle_browser_timeout: Duration,
    ) -> std::thread::JoinHandle<()> {
        trace!("Starting handle_incoming_messages");
        std::thread::spawn(move || {
            trace!("Inside handle_incoming_messages thread");
            // this iterator calls .recv() under the hood, so can block thread forever
            // hence need for Connection Shutdown
            loop {
                match shutdown_rx.try_recv() {
                    Ok(()) | Err(TryRecvError::Disconnected) => {
                        info!("Transport incoming message loop loop received shutdown message");
                        break;
                    }
                    Err(TryRecvError::Empty) => {}
                }
                match messages_rx.recv_timeout(idle_browser_timeout) {
                    Err(recv_timeout_error) => {
                        match recv_timeout_error {
                            RecvTimeoutError::Timeout => {
                                error!(
                                    "Transport loop got a timeout while listening for messages (Chrome #{process_id:?})",
                                );
                            }
                            RecvTimeoutError::Disconnected => {
                                error!(
                                    "Transport loop got disconnected from WS's sender (Chrome #{process_id:?})",
                                );
                            }
                        }
                        break;
                    }
                    Ok(message) => match message {
                        Message::ConnectionShutdown => {
                            info!("Received shutdown message");
                            break;
                        }
                        Message::Response(response_to_browser_method_call) => {
                            if waiting_call_registry
                                .resolve_call(response_to_browser_method_call)
                                .is_err()
                            {
                                warn!(
                                    "The browser registered a call but then closed its receiving channel"
                                );
                                break;
                            }
                        }

                        Message::SessionEvent {
                            ..
                        } => {}
                        Message::Event(browser_event) => match browser_event {
                            Event::ReceivedMessageFromTarget(target_message_event) => {
                                let session_id = target_message_event.params.session_id.into();
                                let raw_message = target_message_event.params.message;

                                let msg_res = parse_raw_message(&raw_message);
                                match msg_res {
                                    Ok(target_message) => match target_message {
                                        Message::Event(event) => {
                                            match listeners
                                                .lock()
                                                .unwrap()
                                                .get(&ListenerId::SessionId(session_id))
                                            {
                                                Some(Listener::Legacy(tx)) => {
                                                    let _ = tx.send(event);
                                                }
                                                Some(Listener::Routed(tx)) => {
                                                    let _ = tx.send(TargetEvent {
                                                        session_id: None,
                                                        event,
                                                    });
                                                }
                                                None => {}
                                            }
                                        }
                                        Message::SessionEvent {
                                            session_id: child,
                                            event,
                                        } => {
                                            if let Some(Listener::Routed(tx)) = listeners
                                                .lock()
                                                .unwrap()
                                                .get(&ListenerId::SessionId(session_id))
                                            {
                                                let _ = tx.send(TargetEvent {
                                                    session_id: Some(child),
                                                    event,
                                                });
                                            }
                                        }

                                        Message::Response(resp) => {
                                            if waiting_call_registry.resolve_call(resp).is_err() {
                                                warn!(
                                                    "The browser registered a call but then closed its receiving channel"
                                                );
                                                break;
                                            }
                                        }
                                        Message::ConnectionShutdown => {}
                                    },
                                    Err(e) => {
                                        trace!(
                                            "Message from target isn't recognised: {:?} - {}",
                                            &raw_message,
                                            e,
                                        );
                                    }
                                }
                            }

                            _ => {
                                let mut listeners = listeners.lock().unwrap();
                                if let Some(Listener::Legacy(tx)) =
                                    listeners.get(&ListenerId::Browser)
                                {
                                    if tx.send(browser_event).is_err() {
                                        warn!(
                                            "Browser event listener disconnected; retiring listener, not shared CDP transport"
                                        );
                                        listeners.remove(&ListenerId::Browser);
                                    }
                                }
                            }
                        },
                    },
                }
            }

            info!("Shutting down message handling loop");

            // Need to do this because otherwise WS thread might block forever
            conn.shutdown();

            open.store(false, Ordering::SeqCst);
            waiting_call_registry.cancel_outstanding_method_calls();
            let mut listeners = listeners.lock().unwrap();
            *listeners = HashMap::new();
            info!("cleared listeners, I think");
        })
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod deadline_tests {
    use super::*;
    use crate::protocol::cdp::Browser::GetVersion;
    use serde_json::{Value, json};
    use std::net::{TcpListener, TcpStream};
    use tungstenite::{WebSocket, accept};

    fn fixture(
        script: impl FnOnce(WebSocket<TcpStream>) + Send + 'static,
    ) -> (Transport, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!(
            "ws://{}/devtools/browser/test",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let thread = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            script(accept(stream).unwrap());
        });
        (
            Transport::new(url, None, Duration::from_secs(86_400), None).unwrap(),
            thread,
        )
    }

    fn read_call(ws: &mut WebSocket<TcpStream>) -> Value {
        serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap()
    }
    fn reply(ws: &mut WebSocket<TcpStream>, id: &Value) {
        ws.send(tungstenite::Message::text(json!({"id":id,"result": {
            "protocolVersion":"1.3", "product":"fake", "revision":"test", "userAgent":"fake", "jsVersion":"1"
        }}).to_string())).unwrap();
    }
    fn assert_timeout(error: anyhow::Error) {
        assert!(
            error.downcast_ref::<CommandTimeout>().is_some(),
            "wrong error: {error:#}"
        );
    }
    fn empty(transport: &Transport) {
        assert_eq!(
            transport.waiting_call_registry.calls_len(),
            0,
            "deadline leaked a waiter"
        );
    }

    fn send_json(ws: &mut WebSocket<TcpStream>, value: Value) {
        ws.send(tungstenite::Message::text(value.to_string()))
            .unwrap();
    }

    fn target_created(id: &str) -> Value {
        json!({"method":"Target.targetCreated", "params":{"targetInfo":{
            "targetId":id, "type":"page", "title":"fixture", "url":"about:blank",
            "attached":false, "canAccessOpener":false
        }}})
    }

    #[test]
    fn command_dispatch_receipt_seals_once_across_threads_and_resets_on_drop() {
        use crate::protocol::cdp::Page;

        let (transport, server) = fixture(|mut ws| {
            let outer = read_call(&mut ws);
            assert_eq!(outer["method"], "Target.sendMessageToTarget");
            let inner: Value =
                serde_json::from_str(outer["params"]["message"].as_str().unwrap()).unwrap();
            assert_eq!(inner["method"], "Page.getLayoutMetrics");
            let raw = read_call(&mut ws);
            assert_eq!(raw["method"], "Runtime.getIsolateId");
            send_json(&mut ws, json!({"id":raw["id"], "result":{"id":"fixture"}}));
            let _ = ws.read();
        });
        let session = SessionId::from("page".to_string());
        let recording = transport.record_command_dispatches(&session);
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    drop(
                        transport
                            .send_method_on_target(&session, Page::GetLayoutMetrics(None))
                            .unwrap(),
                    );
                })
                .join()
                .unwrap();
        });
        transport.seal_command_dispatch_recording(&SessionId::from("other-page".to_string()));
        assert!(recording.snapshot().before_publication.is_none());
        transport.seal_command_dispatch_recording(&session);
        assert_eq!(
            transport
                .call_method_json("Runtime.getIsolateId", Value::Null, Some(session.as_str()))
                .unwrap()["id"],
            "fixture"
        );
        transport.seal_command_dispatch_recording(&session);
        let sealed = CommandDispatchCounts {
            layout_metrics: 1,
            ..Default::default()
        };
        let snapshot = recording.snapshot();
        assert_eq!(snapshot.before_publication, Some(sealed));
        assert_eq!(
            snapshot.total,
            CommandDispatchCounts {
                runtime: 1,
                ..sealed
            }
        );
        drop(recording);
        let recording = transport.record_command_dispatches(&session);
        assert_eq!(recording.snapshot().total, CommandDispatchCounts::default());
        assert!(recording.snapshot().before_publication.is_none());
        empty(&transport);
        transport.shutdown();
        server.join().unwrap();
    }

    #[test]
    fn dropped_browser_listener_preserves_response_routing() {
        let (transport, server) = fixture(move |mut ws| {
            let call = read_call(&mut ws);
            send_json(&mut ws, target_created("orphan"));
            reply(&mut ws, &call["id"]);
            let _ = ws.read();
        });
        drop(transport.listen_to_browser_events());
        transport
            .set_default_command_timeout(Duration::from_secs(2))
            .unwrap();
        let result = transport.call_method_on_browser(GetVersion(None));
        transport.shutdown();
        server.join().unwrap();
        empty(&transport);
        assert!(transport.incoming_thread.lock().unwrap().is_none());
        assert_eq!(
            result
                .expect("dropped listener killed unrelated RPC")
                .product,
            "fake"
        );
    }

    fn failed_tab_initialization_preserves_browser(fail_page_enable: bool) {
        use crate::browser::Browser;

        let (failed_tx, failed_rx) = mpsc::channel();
        let (transport, server) = fixture(move |mut ws| {
            let discover = read_call(&mut ws);
            assert_eq!(discover["method"], "Target.setDiscoverTargets");
            send_json(&mut ws, json!({"id":discover["id"], "result":{}}));
            send_json(&mut ws, target_created("ephemeral"));
            while let Ok(message) = ws.read() {
                if !message.is_text() {
                    break;
                }
                let text = message.to_text().unwrap();
                let call: Value = serde_json::from_str(text).unwrap();
                match call["method"].as_str().unwrap() {
                    "Target.attachToTarget" => {
                        if call["params"]["targetId"] == "ephemeral" && !fail_page_enable {
                            send_json(
                                &mut ws,
                                json!({"id":call["id"], "error":{
                                    "code":-32000,"message":"No target with given id found"
                                }}),
                            );
                            send_json(
                                &mut ws,
                                json!({"method":"Target.targetDestroyed",
                                "params":{"targetId":"ephemeral"}}),
                            );
                            failed_tx.send(()).unwrap();
                        } else {
                            let session = if call["params"]["targetId"] == "ephemeral" {
                                "ephemeral-session"
                            } else {
                                "valid-session"
                            };
                            send_json(
                                &mut ws,
                                json!({"id":call["id"], "result":{"sessionId":session}}),
                            );
                        }
                    }
                    "Target.sendMessageToTarget" => {
                        let inner: Value =
                            serde_json::from_str(call["params"]["message"].as_str().unwrap())
                                .unwrap();
                        send_json(&mut ws, json!({"id":call["id"], "result":{}}));
                        let failed = call["params"]["sessionId"] == "ephemeral-session";
                        if failed {
                            assert_eq!(inner["method"], "Page.enable");
                        }
                        let response = if failed {
                            json!({"id":inner["id"],"error":{"code":-32000,"message":"Session closed"}})
                        } else {
                            json!({"id":inner["id"],"result":{}})
                        };
                        send_json(
                            &mut ws,
                            json!({"method":"Target.receivedMessageFromTarget", "params":{
                                "sessionId":call["params"]["sessionId"], "message":response.to_string()
                            }}),
                        );
                        if failed {
                            send_json(
                                &mut ws,
                                json!({"method":"Target.targetDestroyed",
                                "params":{"targetId":"ephemeral"}}),
                            );
                            failed_tx.send(()).unwrap();
                        }
                    }
                    "Browser.getVersion" => {
                        reply(&mut ws, &call["id"]);
                        send_json(&mut ws, target_created("valid"));
                    }
                    other => panic!("unexpected method {other}"),
                }
            }
        });
        transport
            .set_default_command_timeout(Duration::from_secs(2))
            .unwrap();
        let transport = Arc::new(transport);
        let browser =
            Browser::create_browser(None, transport.clone(), Duration::from_secs(10), false)
                .unwrap();
        let observed_failure = failed_rx.recv_timeout(Duration::from_secs(3));
        let health = browser.get_version();
        let until = Instant::now() + Duration::from_secs(3);
        let valid_tab_seen = loop {
            if browser
                .get_tabs()
                .lock()
                .unwrap()
                .iter()
                .any(|tab| tab.get_target_id() == "valid")
            {
                break true;
            }
            if health.is_err() || Instant::now() >= until {
                break false;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let targets: Vec<_> = browser
            .get_tabs()
            .lock()
            .unwrap()
            .iter()
            .map(|tab| tab.get_target_id().clone())
            .collect();
        drop(browser);
        transport.shutdown();
        server.join().unwrap();
        // The browser and tab event workers own transport clones. Shutdown disconnects
        // their event channels; wait for them to retire before asserting test outcomes.
        let until = Instant::now() + Duration::from_secs(2);
        while Arc::strong_count(&transport) != 1 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        empty(&transport);
        assert!(transport.incoming_thread.lock().unwrap().is_none());
        assert_eq!(Arc::strong_count(&transport), 1, "event worker leaked");
        observed_failure.expect("fixture did not exercise initialization failure");
        assert_eq!(
            health
                .expect("failed target killed browser health RPC")
                .product,
            "fake"
        );
        assert!(
            valid_tab_seen,
            "browser stopped accepting later valid targets"
        );
        assert_eq!(targets, vec!["valid"]);
    }

    #[test]
    fn failed_attach_preserves_browser_continuity() {
        failed_tab_initialization_preserves_browser(false);
    }

    #[test]
    fn failed_page_enable_preserves_browser_continuity() {
        failed_tab_initialization_preserves_browser(true);
    }

    #[test]
    fn transport_failures_are_witnessed_on_the_calling_thread_only() {
        let (release, wait) = mpsc::channel();
        let (transport, server) = fixture(move |mut ws| {
            let first = read_call(&mut ws);
            wait.recv().unwrap();
            reply(&mut ws, &first["id"]);
            let second = read_call(&mut ws);
            send_json(
                &mut ws,
                json!({"id": second["id"], "error": {
                    "code": -32000,
                    "message": "Unable to make method calls because underlying connection is closed"
                }}),
            );
            let _ = ws.read();
        });
        transport
            .set_default_command_timeout(Duration::from_millis(80))
            .unwrap();
        let before = transport_failures_on_this_thread();
        assert_timeout(
            transport
                .call_method_on_browser(GetVersion(None))
                .unwrap_err(),
        );
        assert_eq!(transport_failures_on_this_thread(), before + 1);
        std::thread::scope(|scope| {
            scope
                .spawn(|| assert_eq!(transport_failures_on_this_thread(), 0))
                .join()
                .unwrap();
        });
        release.send(()).unwrap();
        transport
            .set_default_command_timeout(Duration::from_secs(2))
            .unwrap();
        let quoted = transport
            .call_method_on_browser(GetVersion(None))
            .unwrap_err();
        assert!(quoted.is::<crate::types::RemoteError>(), "{quoted:#}");
        assert_eq!(
            transport_failures_on_this_thread(),
            before + 1,
            "an answer that only quotes a transport failure is not one"
        );
        transport.shutdown();
        let closed = transport
            .call_method_on_browser(GetVersion(None))
            .unwrap_err();
        assert!(closed.is::<ConnectionClosed>(), "{closed:#}");
        assert_eq!(transport_failures_on_this_thread(), before + 2);
        server.join().unwrap();
    }

    #[test]
    fn local_timeout_does_not_witness_transport_loss() {
        let start = transport_failures_on_this_thread();
        let timeout = || {
            anyhow::Error::new(CommandTimeout {
                method: "Page.navigate",
                effect_unknown: true,
            })
        };
        let now = Instant::now();
        let _request = CommandDeadlineGuard::new(now + Duration::from_secs(2));
        {
            let _local = CommandDeadlineGuard::new(now + Duration::from_secs(1));
            let (_, local) = scoped_command_deadline(now + Duration::from_secs(4));
            let _ = attribute_transport_failure(timeout(), local);
            assert_eq!(transport_failures_on_this_thread(), start);
            let _ = attribute_transport_failure(ConnectionClosed {}.into(), true);
            assert_eq!(transport_failures_on_this_thread(), start + 1);
            let cutoff = now + Duration::from_millis(500);
            let (effective, local) = scoped_command_deadline(cutoff);
            assert_eq!(effective, cutoff);
            assert!(!local);
            let _ = attribute_transport_failure(timeout(), local);
            assert_eq!(transport_failures_on_this_thread(), start + 2);
        }
        {
            let _later = CommandDeadlineGuard::new(now + Duration::from_secs(3));
            let (_, local) = scoped_command_deadline(now + Duration::from_secs(4));
            let _ = attribute_transport_failure(timeout(), local);
            assert_eq!(transport_failures_on_this_thread(), start + 3);
        }
    }

    #[test]
    fn missing_response_cleanup_and_late_reply_keep_socket_healthy() {
        let (release, wait) = mpsc::channel();
        let (transport, server) = fixture(move |mut ws| {
            let first = read_call(&mut ws);
            wait.recv().unwrap();
            reply(&mut ws, &first["id"]); // removed waiter: must not panic or retire socket
            let second = read_call(&mut ws);
            reply(&mut ws, &second["id"]);
            let _ = ws.read();
        });
        transport
            .set_default_command_timeout(Duration::from_millis(80))
            .unwrap();
        let start = Instant::now();
        assert_timeout(
            transport
                .call_method_on_browser(GetVersion(None))
                .unwrap_err(),
        );
        assert!(start.elapsed() < Duration::from_secs(2));
        empty(&transport);
        release.send(()).unwrap();
        transport
            .set_default_command_timeout(Duration::from_secs(2))
            .unwrap();
        assert_eq!(
            transport
                .call_method_on_browser(GetVersion(None))
                .unwrap()
                .product,
            "fake"
        );
        transport.shutdown();
        server.join().unwrap();
    }

    #[test]
    fn target_commands_can_be_sent_before_either_response() {
        let (transport, server) = fixture(|mut ws| {
            let calls = [read_call(&mut ws), read_call(&mut ws)];
            for (call, product) in calls.into_iter().zip(["first", "second"]).rev() {
                assert_eq!(call["method"], "Target.sendMessageToTarget");
                assert_eq!(call["params"]["sessionId"], "test");
                let inner: Value =
                    serde_json::from_str(call["params"]["message"].as_str().unwrap()).unwrap();
                assert_eq!(inner["method"], "Browser.getVersion");
                let ack = json!({"id":call["id"], "result":{}});
                if product == "first" {
                    send_json(&mut ws, ack.clone());
                }
                send_json(
                    &mut ws,
                    json!({"method":"Target.receivedMessageFromTarget", "params":{
                        "sessionId":"test", "message": json!({"id": inner["id"], "result":{
                            "protocolVersion":"1.3", "product":product, "revision":"test",
                            "userAgent":"fake", "jsVersion":"1"
                        }}).to_string()
                    }}),
                );
                if product == "second" {
                    send_json(&mut ws, ack);
                }
            }
            let _ = ws.read();
        });
        let session = SessionId::from("test".to_owned());
        let _deadline = CommandDeadlineGuard::new(Instant::now() + Duration::from_secs(3));
        let first = transport
            .send_method_on_target(&session, GetVersion(None))
            .unwrap();
        let second = transport
            .send_method_on_target(&session, GetVersion(None))
            .unwrap();
        assert_eq!(first.wait().unwrap().product, "first");
        assert_eq!(second.wait().unwrap().product, "second");
        empty(&transport);
        transport.shutdown();
        server.join().unwrap();
    }

    fn pending_for_test(registry: &Arc<WaitingCallRegistry>) -> PendingTargetCall<GetVersion> {
        PendingTargetCall {
            outer: TargetReply::Pending(PendingResponse::new(registry, 1)),
            inner: TargetReply::Pending(PendingResponse::new(registry, 2)),
            deadline: Instant::now(),
            local: false,
        }
    }

    fn resolve_test_reply(registry: &WaitingCallRegistry, reply: Value) {
        registry
            .resolve_call(serde_json::from_value(reply).unwrap())
            .unwrap();
    }

    #[test]
    fn polling_requires_both_target_replies_in_either_order() {
        let outer = json!({"id": 1, "result": {}});
        let inner = json!({"id": 2, "result": {
            "protocolVersion":"1.3", "product":"fake", "revision":"test",
            "userAgent":"fake", "jsVersion":"1"
        }});
        for (first, second) in [(&outer, &inner), (&inner, &outer)] {
            let registry = Arc::new(WaitingCallRegistry::new());
            let pending = pending_for_test(&registry);
            let TargetCallPoll::Pending(pending) = pending.poll() else {
                panic!("settled without replies")
            };
            resolve_test_reply(&registry, first.clone());
            let TargetCallPoll::Pending(pending) = pending.poll() else {
                panic!("settled after only the first reply: {first}")
            };
            assert_eq!(registry.calls_len(), 1);
            resolve_test_reply(&registry, second.clone());
            let TargetCallPoll::Settled(result) = pending.poll() else {
                panic!("did not settle with both replies")
            };
            assert_eq!(result.unwrap().product, "fake");
            assert_eq!(registry.calls_len(), 0);
        }
    }

    #[test]
    fn outer_rejection_or_inner_error_settles_without_the_other_reply() {
        for errored in [1, 2] {
            let registry = Arc::new(WaitingCallRegistry::new());
            let pending = pending_for_test(&registry);
            resolve_test_reply(
                &registry,
                json!({"id": errored, "error": {"code": -32000, "message": "rejected"}}),
            );
            let TargetCallPoll::Settled(result) = pending.poll() else {
                panic!("reply {errored} did not reject")
            };
            assert_eq!(
                result
                    .unwrap_err()
                    .downcast_ref::<crate::types::RemoteError>()
                    .unwrap()
                    .code,
                -32000
            );
            assert_eq!(registry.calls_len(), 0);
            resolve_test_reply(&registry, json!({"id": 3 - errored, "result": {}}));
            assert_eq!(registry.calls_len(), 0);
        }
    }

    #[test]
    fn cancelled_target_call_polls_as_connection_closed() {
        let registry = Arc::new(WaitingCallRegistry::new());
        let pending = pending_for_test(&registry);
        resolve_test_reply(&registry, json!({"id": 1, "result": {}}));
        let TargetCallPoll::Pending(pending) = pending.poll() else {
            panic!("settled before cancellation")
        };
        assert_eq!(registry.calls_len(), 1);

        registry.cancel_outstanding_method_calls();
        let TargetCallPoll::Settled(Err(error)) = pending.poll() else {
            panic!("cancelled call did not settle with an error")
        };
        assert!(error.is::<ConnectionClosed>(), "wrong error: {error:#}");
        assert_eq!(registry.calls_len(), 0);
    }

    #[test]
    fn dropping_a_partly_confirmed_call_releases_the_remaining_waiter() {
        let registry = Arc::new(WaitingCallRegistry::new());
        let pending = pending_for_test(&registry);
        resolve_test_reply(&registry, json!({"id": 1, "result": {}}));
        let TargetCallPoll::Pending(pending) = pending.poll() else {
            panic!("settled after outer only")
        };
        assert_eq!(registry.calls_len(), 1);
        drop(pending);
        assert_eq!(registry.calls_len(), 0);
    }

    #[test]
    fn target_send_after_shutdown_is_not_dispatched_and_registers_no_waiters() {
        let (transport, server) = fixture(|mut ws| {
            while let Ok(message) = ws.read() {
                assert!(
                    !message.is_text() && !message.is_binary(),
                    "unexpected CDP call"
                );
            }
        });
        let session = SessionId::from("test".to_owned());
        transport.shutdown();
        let next_id = transport.call_id_counter.load(Ordering::SeqCst);

        let error = transport
            .send_method_on_target(&session, GetVersion(None))
            .err()
            .expect("closed transport accepted a target call");
        assert!(error.is::<ConnectionClosed>(), "wrong error: {error:#}");
        assert_eq!(transport.call_id_counter.load(Ordering::SeqCst), next_id);
        empty(&transport);
        server.join().unwrap();
    }

    #[test]
    fn target_send_expiry_timeout_and_drop_clean_waiters() {
        let (seen, received) = mpsc::channel();
        let (transport, server) = fixture(move |mut ws| {
            for _ in 0..2 {
                let call = read_call(&mut ws);
                assert_eq!(call["method"], "Target.sendMessageToTarget");
                seen.send(()).unwrap();
            }
            let _ = ws.read();
        });
        let session = SessionId::from("test".to_owned());
        let first = transport
            .send_method_on_target(&session, GetVersion(None))
            .unwrap();
        received.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(transport.waiting_call_registry.calls_len(), 2);
        drop(first);
        empty(&transport);
        let second = transport
            .send_method_on_target(&session, GetVersion(None))
            .unwrap();
        received.recv_timeout(Duration::from_secs(3)).unwrap();
        let _deadline = CommandDeadlineGuard::new(Instant::now());
        let error = second.wait().unwrap_err();
        let timeout = error.downcast_ref::<CommandTimeout>().unwrap();
        assert!(timeout.effect_unknown);
        assert_eq!(timeout.method, "Browser.getVersion");
        empty(&transport);
        let Err(error) = transport.send_method_on_target(&session, GetVersion(None)) else {
            panic!("sent a command after its deadline");
        };
        let timeout = error.downcast_ref::<CommandTimeout>().unwrap();
        assert!(!timeout.effect_unknown);
        assert_eq!(timeout.method, "Browser.getVersion");
        empty(&transport);
        transport.shutdown();
        server.join().unwrap();
    }

    #[test]
    fn missing_target_ack_cleans_both_waiters() {
        let (seen, received) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let (transport, server) = fixture(move |mut ws| {
            let call = read_call(&mut ws);
            assert_eq!(call["method"], "Target.sendMessageToTarget");
            seen.send(()).unwrap();
            wait.recv().unwrap();
        });
        let transport = Arc::new(transport);
        let t = transport.clone();
        let caller = std::thread::spawn(move || {
            t.call_method_with_deadline(
                GetVersion(None),
                MethodDestination::Target("test".to_string().into()),
                Instant::now() + Duration::from_millis(100),
            )
        });
        received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_timeout(caller.join().unwrap().unwrap_err());
        empty(&transport);
        transport.shutdown();
        release.send(()).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn cancellation_drains_waiters_and_joins_workers() {
        let (seen, received) = mpsc::channel();
        let (transport, server) = fixture(move |mut ws| {
            read_call(&mut ws);
            seen.send(()).unwrap();
            let _ = ws.read();
        });
        let transport = Arc::new(transport);
        let t = transport.clone();
        let (done, result) = mpsc::channel();
        let caller = std::thread::spawn(move || {
            let _ = done.send(t.call_method_on_browser(GetVersion(None)));
        });
        received.recv_timeout(Duration::from_secs(2)).unwrap();
        let start = Instant::now();
        transport.cancellation_handle().cancel();
        let outcome = result.recv_timeout(Duration::from_secs(2));
        // Always unblock and retire even under a cancellation mutant.
        transport.shutdown();
        caller.join().unwrap();
        let error = outcome
            .expect("cancellation did not interrupt pending command")
            .unwrap_err();
        assert!(error.downcast_ref::<ConnectionClosed>().is_some());
        empty(&transport);
        transport.shutdown();
        assert!(transport.incoming_thread.lock().unwrap().is_none());
        assert!(start.elapsed() < Duration::from_secs(2));
        server.join().unwrap();
    }

    #[test]
    fn expired_request_guard_prevents_hidden_default_call_send() {
        let (transport, server) = fixture(move |mut ws| {
            assert!(
                ws.read().is_err(),
                "expired request unexpectedly dispatched"
            );
        });
        let _guard = CommandDeadlineGuard::new(Instant::now());
        let error = transport
            .call_method_on_browser(GetVersion(None))
            .unwrap_err();
        assert!(error
            .to_string()
            .starts_with("CDP command deadline exceeded:"));
        assert!(
            !error
                .downcast_ref::<CommandTimeout>()
                .unwrap()
                .effect_unknown
        );
        empty(&transport);
        transport.shutdown();
        server.join().unwrap();
    }
}
