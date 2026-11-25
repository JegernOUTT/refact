use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use headless_chrome::browser::transport::{CommandDeadlineGuard, CommandTimeout};
use headless_chrome::protocol::cdp::{Browser as Cdp, Target};
use headless_chrome::types::RemoteError;
use headless_chrome::Browser;

use crate::RuntimeOwnership;

const DISCOVERY_GRACE: Duration = Duration::from_secs(2);
const VIEWER_GRACE: Duration = Duration::from_secs(2);
const OPERATION_GRACE: Duration = Duration::from_secs(5);
const SWEEP: Duration = Duration::from_secs(1);
const BACKOFF: Duration = Duration::from_secs(3);
const COMMAND_BUDGET: Duration = Duration::from_millis(750);
const RESOLVES_PER_TICK: usize = 8;
const WINDOWS_PER_TICK: usize = 4;
pub const ADMISSION_BUDGET: Duration = Duration::from_secs(3);
const NOT_DISPATCHED: &str = "browser visibility unavailable; action was not dispatched";

type WindowId = Cdp::WindowID;
type Bounds = Cdp::WindowState;

#[derive(Clone, Copy)]
pub enum LeaseKind {
    Viewer,
    Operation,
    /// For exact fan-out calls which do not require the tab to be foreground in its window.
    BackgroundOperation,
}

impl LeaseKind {
    fn needs_foreground(self) -> bool {
        !matches!(self, Self::BackgroundOperation)
    }

    fn grace(self) -> Duration {
        match self {
            Self::Viewer => VIEWER_GRACE,
            Self::Operation | Self::BackgroundOperation => OPERATION_GRACE,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowState {
    Unknown,
    Visible,
    Hidden,
    NeedsNormal,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Transition {
    Read,
    Minimize,
    EnsureNormal,
}

struct Window {
    state: WindowState,
    in_flight: Option<Transition>,
    retry_at: Instant,
    minimize_after: Instant,
    policy_may_have_hidden: bool,
    recheck_normal: bool,
}

impl Window {
    fn new(epoch: u64, bounds: Option<Bounds>, now: Instant) -> Self {
        Self {
            state: if epoch == 0 {
                observed(bounds)
            } else {
                WindowState::NeedsNormal
            },
            in_flight: None,
            retry_at: now,
            minimize_after: now,
            policy_may_have_hidden: false,
            recheck_normal: false,
        }
    }
}

fn observed(bounds: Option<Bounds>) -> WindowState {
    match bounds {
        Some(Bounds::Minimized) => WindowState::Hidden,
        Some(_) => WindowState::Visible,
        None => WindowState::Unknown,
    }
}

struct LeaseDemand {
    kind: LeaseKind,
    admitted: bool,
}

struct Member {
    serial: u64,
    window: Option<WindowId>,
    idle_at: Instant,
    leases: HashMap<u64, LeaseDemand>,
    resolve_at: Instant,
    resolving: bool,
}

#[derive(Default)]
struct WindowDemand {
    idle_at: Option<Instant>,
    leased: bool,
}

struct Plan {
    next: Option<Instant>,
    due: Vec<(WindowId, Transition)>,
    minimize_due: bool,
}

struct State {
    epoch: u64,
    stopped: bool,
    reconnecting: bool,
    no_minimize: bool,
    serial: u64,
    revision: u64,
    close_revision: u64,
    members: HashMap<String, Member>,
    windows: HashMap<WindowId, Window>,
    issued_minimizes: HashMap<WindowId, u64>,
    oldest_uncertain_minimize: HashMap<WindowId, u64>,
    sweep_at: Instant,
    inventory_complete: bool,
    inventory_failed: bool,
}

impl State {
    fn new(epoch: u64, now: Instant) -> Self {
        Self {
            epoch,
            stopped: false,
            reconnecting: false,
            no_minimize: false,
            serial: 0,
            revision: 0,
            close_revision: 0,
            members: HashMap::new(),
            windows: HashMap::new(),
            issued_minimizes: HashMap::new(),
            oldest_uncertain_minimize: HashMap::new(),
            sweep_at: now,
            inventory_complete: false,
            inventory_failed: false,
        }
    }

    fn next_serial(&mut self) -> u64 {
        self.serial += 1;
        self.serial
    }

    fn add_member(&mut self, target: String, now: Instant) {
        let serial = self.next_serial();
        self.members.insert(
            target,
            Member {
                serial,
                window: None,
                idle_at: now + DISCOVERY_GRACE,
                leases: HashMap::new(),
                resolve_at: now,
                resolving: false,
            },
        );
    }

    fn acquire(&mut self, target: &str, kind: LeaseKind, now: Instant) -> u64 {
        if !self.members.contains_key(target) {
            self.add_member(target.to_owned(), now);
            self.inventory_complete = false;
            self.sweep_at = now;
        }
        let token = self.next_serial();
        self.members.get_mut(target).unwrap().leases.insert(
            token,
            LeaseDemand {
                kind,
                admitted: false,
            },
        );
        self.revision += 1;
        token
    }

    fn release(&mut self, target: &str, token: u64, now: Instant) {
        let Some(member) = self.members.get_mut(target) else {
            return;
        };
        let Some(demand) = member.leases.remove(&token) else {
            return;
        };
        if demand.admitted {
            member.idle_at = member.idle_at.max(now + demand.kind.grace());
        }
        self.revision += 1;
    }

    fn prune_windows(&mut self) {
        let known: HashSet<_> = self.members.values().filter_map(|m| m.window).collect();
        let complete = self.inventory_complete && self.members.values().all(|m| m.window.is_some());
        self.windows.retain(|id, window| {
            window.in_flight.is_some()
                || known.contains(id)
                || (!complete && window.policy_may_have_hidden)
        });
    }

    fn conflict(&self, id: WindowId, target: &str) -> bool {
        self.members.iter().any(|(other, member)| {
            other != target
                && member.window == Some(id)
                && member
                    .leases
                    .values()
                    .any(|lease| lease.admitted && lease.kind.needs_foreground())
        })
    }

    fn next_lookup(&self) -> Option<(&str, Instant)> {
        self.members
            .iter()
            .filter(|(_, member)| member.window.is_none() && !member.resolving)
            .min_by_key(|(_, member)| (member.resolve_at, member.serial))
            .map(|(target, member)| (target.as_str(), member.resolve_at))
    }

    fn quarantined(&self, id: WindowId) -> bool {
        self.issued_minimizes
            .get(&id)
            .is_some_and(|&epoch| epoch != self.epoch)
            || self
                .oldest_uncertain_minimize
                .get(&id)
                .is_some_and(|&epoch| epoch != self.epoch)
    }

    fn window_plan(&self, now: Instant) -> Plan {
        let mut fully_known = self.inventory_complete && self.sweep_at > now;
        let mut demand = HashMap::<WindowId, WindowDemand>::new();
        for member in self.members.values() {
            if let Some(id) = member.window {
                let aggregate = demand.entry(id).or_default();
                aggregate.leased |= !member.leases.is_empty();
                aggregate.idle_at = aggregate.idle_at.max(Some(member.idle_at));
            } else {
                fully_known = false;
            }
        }
        let mut next = None;
        let mut due = Vec::with_capacity(WINDOWS_PER_TICK);
        let mut minimize_due = false;
        for (&id, window) in &self.windows {
            if window.in_flight.is_some() {
                continue;
            }
            let candidate = if window.policy_may_have_hidden
                && (window.state == WindowState::NeedsNormal || self.no_minimize)
            {
                Some((window.retry_at, Transition::EnsureNormal))
            } else if let Some(demand) = demand
                .get(&id)
                .filter(|d| fully_known && !self.no_minimize && !d.leased && !self.quarantined(id))
            {
                let idle = demand
                    .idle_at
                    .unwrap()
                    .max(window.retry_at)
                    .max(window.minimize_after);
                match window.state {
                    WindowState::Visible => Some((idle, Transition::Minimize)),
                    WindowState::Unknown => Some((idle, Transition::Read)),
                    WindowState::NeedsNormal => Some((idle, Transition::EnsureNormal)),
                    WindowState::Hidden => None,
                }
            } else {
                None
            };
            if let Some((at, transition)) = candidate {
                next = Some(next.map_or(at, |next: Instant| next.min(at)));
                if at <= now {
                    minimize_due |= transition == Transition::Minimize;
                    if due.len() < WINDOWS_PER_TICK {
                        due.push((id, transition));
                    }
                }
            }
        }
        Plan {
            next,
            due,
            minimize_due,
        }
    }

    fn next_tick(&self, now: Instant) -> Option<Instant> {
        if self.stopped || self.reconnecting {
            return None;
        }
        let mut at = self.sweep_at;
        if let Some((_, resolve_at)) = self.next_lookup() {
            at = at.min(resolve_at);
        }
        if let Some(window_at) = self.window_plan(now).next {
            at = at.min(window_at);
        }
        Some(at)
    }

    fn unsupported(&mut self, method: &'static str) {
        if !self.no_minimize {
            self.no_minimize = true;
            self.revision += 1;
            tracing::warn!(
                method = method,
                class = "method_not_found",
                "project browser paused window minimization"
            );
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    Unsupported,
    WindowGone,
    Rejected,
    Unavailable,
    UnexpectedBounds,
    NotSent,
}

impl Failure {
    fn classify(remote: Option<&RemoteError>, timeout: Option<&CommandTimeout>) -> Self {
        if timeout.is_some_and(|timeout| !timeout.effect_unknown) {
            return Self::NotSent;
        }
        match remote {
            Some(error) if error.code == -32601 => Self::Unsupported,
            Some(error)
                if error.code == -32000
                    && matches!(
                        error.message.as_str(),
                        "Browser window not found"
                            | "No browser window"
                            | "No window with given id"
                    ) =>
            {
                Self::WindowGone
            }
            Some(_) => Self::Rejected,
            None => Self::Unavailable,
        }
    }
}

type BackendResult<T> = Result<T, Failure>;

trait WindowBackend {
    fn pages(&self) -> BackendResult<HashSet<String>>;
    fn window(&self, target: &str) -> BackendResult<(WindowId, Option<Bounds>)>;
    fn bounds(&self, id: WindowId) -> BackendResult<Bounds>;
    fn set(&self, id: WindowId, state: Bounds) -> BackendResult<()>;
}

impl WindowBackend for Browser {
    fn pages(&self) -> BackendResult<HashSet<String>> {
        self.call_method(Target::GetTargets {
            filter: None,
        })
        .map(|response| {
            response
                .target_infos
                .into_iter()
                .filter(|target| target.Type == "page")
                .map(|target| target.target_id)
                .collect()
        })
        .map_err(|error| Failure::classify(error.downcast_ref(), error.downcast_ref()))
    }

    fn window(&self, target: &str) -> BackendResult<(WindowId, Option<Bounds>)> {
        self.call_method(Cdp::GetWindowForTarget {
            target_id: Some(target.to_owned()),
        })
        .map(|response| (response.window_id, response.bounds.window_state))
        .map_err(|error| Failure::classify(error.downcast_ref(), error.downcast_ref()))
    }

    fn bounds(&self, window_id: WindowId) -> BackendResult<Bounds> {
        self.call_method(Cdp::GetWindowBounds {
            window_id,
        })
        .map_err(|error| Failure::classify(error.downcast_ref(), error.downcast_ref()))?
        .bounds
        .window_state
        .ok_or(Failure::UnexpectedBounds)
    }

    fn set(&self, window_id: WindowId, state: Bounds) -> BackendResult<()> {
        self.call_method(Cdp::SetWindowBounds {
            window_id,
            bounds: Cdp::Bounds {
                left: None,
                top: None,
                width: None,
                height: None,
                window_state: Some(state),
            },
        })
        .map(|_| ())
        .map_err(|error| Failure::classify(error.downcast_ref(), error.downcast_ref()))
    }
}

const LOOKUP: &str = "Browser.getWindowForTarget";
const READ: &str = "Browser.getWindowBounds";
const WRITE: &str = "Browser.setWindowBounds";
const INVENTORY: &str = "Target.getTargets";

pub(crate) struct Visibility {
    state: Mutex<State>,
    changed: Condvar,
    tick_running: AtomicBool,
    shutdown: Arc<AtomicBool>,
    wake_scheduler: fn(),
    clock: Box<dyn Fn() -> Instant + Send + Sync>,
}

impl Visibility {
    pub fn viewer_attached(&self, target: &str) -> bool {
        let state = self.lock();
        !state.stopped
            && !state.reconnecting
            && state.members.get(target).is_some_and(|member| {
                member
                    .leases
                    .values()
                    .any(|lease| matches!(lease.kind, LeaseKind::Viewer) && lease.admitted)
            })
    }

    pub(crate) fn new(epoch: u64, shutdown: Arc<AtomicBool>, wake_scheduler: fn()) -> Self {
        Self::with_clock(epoch, shutdown, wake_scheduler, Instant::now)
    }

    fn with_clock(
        epoch: u64,
        shutdown: Arc<AtomicBool>,
        wake_scheduler: fn(),
        clock: impl Fn() -> Instant + Send + Sync + 'static,
    ) -> Self {
        Self {
            state: Mutex::new(State::new(epoch, clock())),
            changed: Condvar::new(),
            tick_running: AtomicBool::new(false),
            shutdown,
            wake_scheduler,
            clock: Box::new(clock),
        }
    }

    fn now(&self) -> Instant {
        (self.clock)()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn notify(&self) {
        self.changed.notify_all();
        (self.wake_scheduler)();
    }

    pub(crate) fn stop(&self) {
        self.lock().stopped = true;
        self.notify();
    }

    pub(crate) fn before_reconnect(&self) {
        // Do not wait for the old socket. A command already sent may still take effect.
        self.lock().reconnecting = true;
        self.notify();
    }

    pub(crate) fn reconnect(&self, epoch: u64) {
        let mut state = self.lock();
        if !state.stopped {
            let now = self.now();
            let mut next = State::new(epoch, now);
            next.no_minimize = state.no_minimize;
            next.issued_minimizes = std::mem::take(&mut state.issued_minimizes);
            next.oldest_uncertain_minimize = std::mem::take(&mut state.oldest_uncertain_minimize);
            for (&id, window) in &state.windows {
                if window.policy_may_have_hidden || next.quarantined(id) {
                    let mut risk = Window::new(epoch, None, now);
                    risk.policy_may_have_hidden = true;
                    next.windows.insert(id, risk);
                }
            }
            *state = next;
        }
        drop(state);
        self.notify();
    }

    pub(crate) fn close(&self, target: &str) {
        let mut state = self.lock();
        state.members.remove(target);
        state.inventory_complete = false;
        state.sweep_at = self.now();
        state.revision += 1;
        state.close_revision += 1;
        state.prune_windows();
        self.notify();
    }

    fn may_work(&self, state: &State, epoch: u64, current: &impl Fn() -> bool) -> bool {
        state.epoch == epoch
            && !state.stopped
            && !state.reconnecting
            && !self.shutdown.load(Ordering::Relaxed)
            && current()
    }

    fn command<T>(
        &self,
        deadline: Instant,
        may_call: impl FnOnce() -> bool,
        call: impl FnOnce() -> BackendResult<T>,
    ) -> BackendResult<T> {
        if self.now() >= deadline || !may_call() {
            return Err(Failure::NotSent);
        }
        let _deadline = CommandDeadlineGuard::new(deadline.min(self.now() + COMMAND_BUDGET));
        call()
    }

    fn resolve(
        &self,
        backend: &impl WindowBackend,
        epoch: u64,
        target: &str,
        serial: u64,
        deadline: Instant,
        current: &impl Fn() -> bool,
    ) {
        let result = self.command(
            deadline,
            || self.may_work(&self.lock(), epoch, current),
            || backend.window(target),
        );
        let now = self.now();
        let mut state = self.lock();
        if state.epoch != epoch || state.stopped || state.reconnecting {
            return;
        }
        if matches!(result, Err(Failure::Unsupported)) {
            state.unsupported(LOOKUP);
        }
        let Some(member) = state.members.get_mut(target).filter(|m| m.serial == serial) else {
            self.notify();
            return;
        };
        member.resolving = false;
        match result {
            Ok((id, bounds)) => {
                member.window = Some(id);
                state
                    .windows
                    .entry(id)
                    .or_insert_with(|| Window::new(epoch, bounds, now));
            }
            Err(failure) => {
                if failure != Failure::NotSent {
                    member.resolve_at = now + BACKOFF;
                }
                if !matches!(failure, Failure::Unsupported | Failure::NotSent) {
                    tracing::debug!(method = LOOKUP, class = ?failure, "project browser window membership unresolved");
                }
            }
        }
        state.revision += 1;
        self.notify();
    }

    fn transition(
        &self,
        backend: &impl WindowBackend,
        epoch: u64,
        id: WindowId,
        transition: Transition,
        deadline: Instant,
        current: &impl Fn() -> bool,
        attempts: usize,
    ) -> BackendResult<()> {
        let may_call = || {
            let state = self.lock();
            self.may_work(&state, epoch, current)
        };
        let read = || {
            self.command(deadline, may_call, || backend.bounds(id))
                .map_err(|e| (READ, e))
        };
        let set = |bounds| {
            self.command(deadline, may_call, || backend.set(id, bounds))
                .map_err(|e| (WRITE, e))
        };
        let result = match transition {
            Transition::Read => read(),
            Transition::Minimize => self
                .command(
                    deadline,
                    || {
                        let mut state = self.lock();
                        if !self.may_work(&state, epoch, current)
                            || state.no_minimize
                            || state.quarantined(id)
                        {
                            return false;
                        }
                        state.issued_minimizes.insert(id, epoch);
                        true
                    },
                    || backend.set(id, Bounds::Minimized),
                )
                .map(|()| Bounds::Minimized)
                .map_err(|e| (WRITE, e)),
            Transition::EnsureNormal => {
                let confirm = || {
                    set(Bounds::Normal)?;
                    match read()? {
                        Bounds::Normal => Ok(Bounds::Normal),
                        _ => Err((READ, Failure::UnexpectedBounds)),
                    }
                };
                let mut result = confirm();
                for _ in 1..attempts {
                    if !matches!(
                        result,
                        Err((
                            _,
                            Failure::Rejected | Failure::Unavailable | Failure::UnexpectedBounds
                        ))
                    ) || self.now() >= deadline
                        || !may_call()
                    {
                        break;
                    }
                    result = confirm();
                }
                result
            }
        };
        let now = self.now();
        let mut state = self.lock();
        if transition == Transition::Minimize && state.issued_minimizes.get(&id) == Some(&epoch) {
            state.issued_minimizes.remove(&id);
            if matches!(result, Err((_, Failure::Unavailable))) {
                state.oldest_uncertain_minimize.entry(id).or_insert(epoch);
            }
            if state.epoch != epoch && !state.stopped {
                let current_epoch = state.epoch;
                let window = state
                    .windows
                    .entry(id)
                    .or_insert_with(|| Window::new(current_epoch, None, now));
                window.state = WindowState::NeedsNormal;
                window.policy_may_have_hidden = true;
                window.retry_at = now;
                window.recheck_normal = window.in_flight == Some(Transition::EnsureNormal);
            }
        }
        if state.epoch != epoch || state.stopped {
            self.notify();
            return Err(Failure::NotSent);
        }
        let Some(window) = state.windows.get_mut(&id) else {
            return Err(Failure::NotSent);
        };
        window.in_flight = None;
        if transition == Transition::EnsureNormal
            && std::mem::take(&mut window.recheck_normal)
            && result.is_ok()
        {
            self.notify();
            return Ok(());
        }
        match result.as_ref() {
            Ok(bounds) => {
                window.state = observed(Some(bounds.clone()));
                window.retry_at = now;
                match transition {
                    Transition::Read => {}
                    Transition::Minimize => window.policy_may_have_hidden = true,
                    Transition::EnsureNormal => window.policy_may_have_hidden = false,
                }
            }
            Err((method, failure)) => {
                let (method, failure) = (*method, *failure);
                if failure != Failure::NotSent {
                    window.retry_at = now + BACKOFF;
                }
                if transition == Transition::Minimize
                    && !matches!(failure, Failure::Unsupported | Failure::NotSent)
                {
                    // A visible read alone cannot discharge an unacknowledged hide.
                    window.state = WindowState::NeedsNormal;
                    window.policy_may_have_hidden = true;
                    window.minimize_after = now + BACKOFF;
                    window.retry_at = now;
                }
                if transition == Transition::EnsureNormal {
                    window.state = WindowState::NeedsNormal;
                }
                if failure == Failure::WindowGone {
                    window.policy_may_have_hidden = false;
                }
                if failure == Failure::Unsupported {
                    state.unsupported(method);
                } else if failure != Failure::NotSent {
                    tracing::debug!(method = method, class = ?failure, "project browser visibility transition failed");
                }
                if failure == Failure::WindowGone {
                    for member in state
                        .members
                        .values_mut()
                        .filter(|member| member.window == Some(id))
                    {
                        member.window = None;
                        member.resolve_at = now + BACKOFF;
                    }
                    state.inventory_complete = false;
                    state.sweep_at = now;
                    state.revision += 1;
                }
            }
        }
        self.notify();
        result.map(|_| ()).map_err(|(_, failure)| failure)
    }

    pub(crate) fn acquire(
        self: &Arc<Self>,
        owner: &RuntimeOwnership,
        epoch: u64,
        target: &str,
        kind: LeaseKind,
        deadline: Instant,
    ) -> Result<VisibilityLease, String> {
        let browser = owner
            .visibility_connection(epoch)
            .ok_or_else(|| NOT_DISPATCHED.to_owned())?;
        self.acquire_with(&browser, epoch, target, kind, deadline, || {
            owner.is_connection_epoch(epoch)
        })
    }

    fn acquire_with(
        self: &Arc<Self>,
        backend: &impl WindowBackend,
        epoch: u64,
        target: &str,
        kind: LeaseKind,
        deadline: Instant,
        current: impl Fn() -> bool,
    ) -> Result<VisibilityLease, String> {
        let unavailable = || NOT_DISPATCHED.to_owned();
        let mut state = self.lock();
        if self.now() >= deadline || !self.may_work(&state, epoch, &current) {
            return Err(unavailable());
        }
        let token = state.acquire(target, kind, self.now());
        let lease = VisibilityLease {
            visibility: self.clone(),
            epoch,
            target: target.to_owned(),
            token,
        };
        loop {
            let now = self.now();
            if now >= deadline || !self.may_work(&state, epoch, &current) {
                break;
            }
            let Some(member) = state
                .members
                .get(target)
                .filter(|member| member.leases.contains_key(&token))
            else {
                break;
            };
            if let Some(id) = member.window {
                if kind.needs_foreground() && state.conflict(id, target) {
                    break;
                }
                let quarantined = state.quarantined(id);
                let Some(window) = state.windows.get_mut(&id) else {
                    break;
                };
                if window.in_flight.is_none() {
                    let transition = match window.state {
                        WindowState::Visible => {
                            if quarantined {
                                break;
                            }
                            state
                                .members
                                .get_mut(target)
                                .unwrap()
                                .leases
                                .get_mut(&token)
                                .unwrap()
                                .admitted = true;
                            return Ok(lease);
                        }
                        WindowState::Hidden | WindowState::NeedsNormal => Transition::EnsureNormal,
                        WindowState::Unknown => Transition::Read,
                    };
                    if window.retry_at > now {
                        break;
                    }
                    window.in_flight = Some(transition);
                    drop(state);
                    let result =
                        self.transition(backend, epoch, id, transition, deadline, &current, 2);
                    state = self.lock();
                    if result.is_err() {
                        break;
                    }
                    continue;
                }
            } else if !member.resolving {
                if member.resolve_at > now {
                    break;
                }
                let serial = member.serial;
                state.members.get_mut(target).unwrap().resolving = true;
                drop(state);
                self.resolve(backend, epoch, target, serial, deadline, &current);
                state = self.lock();
                continue;
            }
            let (guard, timeout) = self
                .changed
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|error| error.into_inner());
            state = guard;
            if timeout.timed_out() {
                break;
            }
        }
        drop(state);
        Err(unavailable())
    }

    fn inventory(
        &self,
        backend: &impl WindowBackend,
        epoch: u64,
        deadline: Instant,
        current: &impl Fn() -> bool,
    ) -> bool {
        // A result cannot disprove targets registered during its own inventory read.
        let (through, close_revision) = {
            let state = self.lock();
            (state.serial, state.close_revision)
        };
        let pages = self.command(
            deadline,
            || self.may_work(&self.lock(), epoch, current),
            || backend.pages(),
        );
        let mut state = self.lock();
        if state.epoch != epoch || state.stopped || state.reconnecting {
            return false;
        }
        if state.close_revision != close_revision {
            return false;
        }
        let now = self.now();
        let fresh = pages.is_ok();
        match pages {
            Ok(pages) => {
                state.sweep_at = now + SWEEP;
                state.inventory_failed = false;
                state.members.retain(|target, member| {
                    pages.contains(target) || member.serial > through || !member.leases.is_empty()
                });
                state.inventory_complete =
                    state.members.keys().all(|target| pages.contains(target));
                for target in pages {
                    if !state.members.contains_key(&target) {
                        state.add_member(target, now);
                    }
                }
                state.prune_windows();
            }
            Err(Failure::NotSent) => return false,
            Err(failure) => {
                if !state.inventory_failed {
                    tracing::warn!(method = INVENTORY, class = ?failure, "project browser visibility inventory unresolved");
                }
                state.inventory_failed = true;
                state.inventory_complete = false;
                state.sweep_at = now + BACKOFF;
            }
        }
        state.revision += 1;
        self.notify();
        fresh
    }

    pub(crate) fn next_tick(&self) -> Option<Instant> {
        if self.shutdown.load(Ordering::Relaxed) || self.tick_running.load(Ordering::Acquire) {
            return None;
        }
        self.lock().next_tick(self.now())
    }

    pub(crate) fn tick(&self, owner: &RuntimeOwnership, cancelled: &AtomicBool) {
        let epoch = owner.connection_epoch();
        if let Some(browser) = owner.visibility_connection(epoch) {
            self.tick_with(&browser, epoch, || {
                !cancelled.load(Ordering::Relaxed) && owner.is_connection_epoch(epoch)
            });
        }
    }

    fn tick_with(&self, backend: &impl WindowBackend, epoch: u64, current: impl Fn() -> bool) {
        if self.tick_running.swap(true, Ordering::AcqRel) {
            return;
        }
        let _slot = TickSlot(self);
        let now = self.now();
        let deadline = now + COMMAND_BUDGET;
        let inventory_due = {
            let state = self.lock();
            if !self.may_work(&state, epoch, &current) {
                return;
            }
            state.sweep_at <= now || state.window_plan(now).minimize_due
        };
        let fresh_inventory = inventory_due && self.inventory(backend, epoch, deadline, &current);
        for _ in 0..RESOLVES_PER_TICK {
            let mut state = self.lock();
            let now = self.now();
            if now >= deadline || !self.may_work(&state, epoch, &current) {
                return;
            }
            let Some((target, at)) = state.next_lookup() else {
                break;
            };
            if at > now {
                break;
            }
            let target = target.to_owned();
            let member = state.members.get_mut(&target).unwrap();
            member.resolving = true;
            let serial = member.serial;
            drop(state);
            self.resolve(backend, epoch, &target, serial, deadline, &current);
        }
        let (revision, plan) = {
            let state = self.lock();
            if !self.may_work(&state, epoch, &current) {
                return;
            }
            (state.revision, state.window_plan(self.now()))
        };
        for (id, transition) in plan.due {
            let mut state = self.lock();
            let now = self.now();
            if now >= deadline || !self.may_work(&state, epoch, &current) {
                return;
            }
            if state.revision != revision {
                break;
            }
            if transition == Transition::Minimize && (!fresh_inventory || state.sweep_at <= now) {
                continue;
            }
            let Some(window) = state.windows.get_mut(&id).filter(|w| w.in_flight.is_none()) else {
                continue;
            };
            window.in_flight = Some(transition);
            drop(state);
            let _ = self.transition(backend, epoch, id, transition, deadline, &current, 1);
        }
    }
}

struct TickSlot<'a>(&'a Visibility);

impl Drop for TickSlot<'_> {
    fn drop(&mut self) {
        self.0.tick_running.store(false, Ordering::Release);
        (self.0.wake_scheduler)();
    }
}

pub struct VisibilityLease {
    visibility: Arc<Visibility>,
    epoch: u64,
    target: String,
    token: u64,
}

impl Drop for VisibilityLease {
    fn drop(&mut self) {
        let mut state = self.visibility.lock();
        if state.epoch == self.epoch && !state.stopped {
            state.release(&self.target, self.token, self.visibility.now());
            self.visibility.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::thread;

    #[derive(Debug, PartialEq)]
    enum Call {
        Pages,
        Lookup(String),
        Read(WindowId),
        Set(WindowId, Bounds),
    }

    struct Pause {
        entered: Sender<()>,
        resume: Receiver<()>,
    }

    impl Pause {
        fn run(self) {
            self.entered.send(()).unwrap();
            self.resume.recv_timeout(Duration::from_secs(3)).unwrap();
        }
    }

    fn pause() -> (Pause, Receiver<()>, Sender<()>) {
        let (entered, entered_rx) = mpsc::channel();
        let (resume_tx, resume) = mpsc::channel();
        (
            Pause {
                entered,
                resume,
            },
            entered_rx,
            resume_tx,
        )
    }

    #[derive(Default)]
    struct Fake {
        calls: Mutex<Vec<Call>>,
        targets: Mutex<HashMap<String, BackendResult<WindowId>>>,
        windows: Mutex<HashMap<WindowId, Bounds>>,
        minimize_error: Mutex<Option<Failure>>,
        normal_results: Mutex<VecDeque<BackendResult<()>>>,
        read_results: Mutex<VecDeque<BackendResult<Bounds>>>,
        pause_minimize: Mutex<Option<Pause>>,
        pause_lookup: Mutex<Option<Pause>>,
    }

    impl Fake {
        fn add(&self, target: &str, id: WindowId) {
            self.targets
                .lock()
                .unwrap()
                .insert(target.to_owned(), Ok(id));
            self.windows
                .lock()
                .unwrap()
                .entry(id)
                .or_insert(Bounds::Normal);
        }

        fn unresolved(&self, target: &str, failure: Failure) {
            self.targets
                .lock()
                .unwrap()
                .insert(target.to_owned(), Err(failure));
        }

        fn take_calls(&self) -> Vec<Call> {
            std::mem::take(&mut *self.calls.lock().unwrap())
        }
    }

    impl WindowBackend for Fake {
        fn pages(&self) -> BackendResult<HashSet<String>> {
            self.calls.lock().unwrap().push(Call::Pages);
            Ok(self.targets.lock().unwrap().keys().cloned().collect())
        }

        fn window(&self, target: &str) -> BackendResult<(WindowId, Option<Bounds>)> {
            self.calls.lock().unwrap().push(Call::Lookup(target.into()));
            let pause = self.pause_lookup.lock().unwrap().take();
            if let Some(pause) = pause {
                pause.run();
            }
            let id = self
                .targets
                .lock()
                .unwrap()
                .get(target)
                .copied()
                .ok_or(Failure::Rejected)??;
            Ok((id, self.windows.lock().unwrap().get(&id).cloned()))
        }

        fn bounds(&self, id: WindowId) -> BackendResult<Bounds> {
            self.calls.lock().unwrap().push(Call::Read(id));
            self.read_results
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| {
                    self.windows
                        .lock()
                        .unwrap()
                        .get(&id)
                        .cloned()
                        .ok_or(Failure::WindowGone)
                })
        }

        fn set(&self, id: WindowId, state: Bounds) -> BackendResult<()> {
            self.calls
                .lock()
                .unwrap()
                .push(Call::Set(id, state.clone()));
            if state == Bounds::Normal {
                self.normal_results
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(Ok(()))?;
            } else {
                assert_eq!(state, Bounds::Minimized);
                let pause = self.pause_minimize.lock().unwrap().take();
                if let Some(pause) = pause {
                    pause.run();
                }
                let failure = self.minimize_error.lock().unwrap().take();
                if failure == Some(Failure::Unavailable) {
                    self.windows.lock().unwrap().insert(id, Bounds::Minimized);
                }
                if let Some(failure) = failure {
                    return Err(failure);
                }
            }
            self.windows.lock().unwrap().insert(id, state);
            Ok(())
        }
    }

    struct Harness {
        visibility: Arc<Visibility>,
        clock: Arc<Mutex<Instant>>,
        backend: Fake,
    }

    impl Harness {
        fn new() -> Self {
            let clock = Arc::new(Mutex::new(Instant::now()));
            let read_clock = clock.clone();
            let visibility = Arc::new(Visibility::with_clock(
                0,
                Arc::new(AtomicBool::new(false)),
                || {},
                move || *read_clock.lock().unwrap(),
            ));
            Self {
                visibility,
                clock,
                backend: Fake::default(),
            }
        }

        fn advance(&self, elapsed: Duration) {
            *self.clock.lock().unwrap() += elapsed;
        }

        fn tick(&self, epoch: u64) {
            self.visibility.tick_with(&self.backend, epoch, || true);
        }

        fn acquire(
            &self,
            epoch: u64,
            target: &str,
            kind: LeaseKind,
        ) -> Result<VisibilityLease, String> {
            self.visibility.acquire_with(
                &self.backend,
                epoch,
                target,
                kind,
                self.visibility.now() + ADMISSION_BUDGET,
                || true,
            )
        }

        fn refuse(&self, epoch: u64, target: &str, kind: LeaseKind) {
            assert_eq!(
                self.acquire(epoch, target, kind).err().as_deref(),
                Some(NOT_DISPATCHED)
            );
        }
    }

    #[test]
    fn grace_is_maximum_across_same_target_overlaps_and_other_window_minimizes() {
        let h = Harness::new();
        h.backend.add("a", 1);
        h.backend.add("b", 2);
        let viewer = h.acquire(0, "a", LeaseKind::Viewer).unwrap();
        assert_eq!(h.backend.take_calls(), [Call::Lookup("a".into())]);
        let operation = h.acquire(0, "a", LeaseKind::Operation).unwrap();
        assert!(h.backend.take_calls().is_empty());
        h.tick(0);
        drop(operation);
        h.advance(DISCOVERY_GRACE);
        h.tick(0);
        assert!(h
            .backend
            .take_calls()
            .contains(&Call::Set(2, Bounds::Minimized)));
        drop(viewer);
        h.advance(VIEWER_GRACE);
        h.tick(0);
        assert_eq!(h.backend.take_calls(), [Call::Pages]);
        h.advance(OPERATION_GRACE - DISCOVERY_GRACE - VIEWER_GRACE);
        h.tick(0);
        assert_eq!(
            h.backend.take_calls(),
            [Call::Pages, Call::Set(1, Bounds::Minimized)]
        );
    }

    #[test]
    fn foreground_conflict_refuses_cross_target_but_background_fanout_is_allowed() {
        let h = Harness::new();
        h.backend.add("a", 1);
        h.backend.add("b", 1);
        let a = h.acquire(0, "a", LeaseKind::Viewer).unwrap();
        h.refuse(0, "b", LeaseKind::Operation);
        let background = h.acquire(0, "b", LeaseKind::BackgroundOperation).unwrap();
        h.backend.take_calls();
        h.advance(DISCOVERY_GRACE);
        drop(a);
        h.tick(0);
        assert_eq!(h.backend.take_calls(), [Call::Pages]);
        let b = h.acquire(0, "b", LeaseKind::Viewer).unwrap();
        assert!(h.backend.take_calls().is_empty());
        drop((b, background));
    }

    #[test]
    fn viewer_waits_for_in_flight_minimize_and_exact_restore_after_ack_loss() {
        let h = Harness::new();
        h.backend.add("a", 1);
        h.tick(0);
        h.advance(DISCOVERY_GRACE);
        h.backend.take_calls();
        *h.backend.minimize_error.lock().unwrap() = Some(Failure::Unavailable);
        let (pause, entered, resume) = pause();
        *h.backend.pause_minimize.lock().unwrap() = Some(pause);
        thread::scope(|scope| {
            let worker = scope.spawn(|| h.tick(0));
            entered.recv_timeout(Duration::from_secs(2)).unwrap();
            let (demand_tx, demand_rx) = mpsc::channel();
            let mut demand_tx = Some(demand_tx);
            let (acquired_tx, acquired_rx) = mpsc::channel();
            let h = &h;
            let viewer = scope.spawn(move || {
                // The first fence precedes lease insertion; the second is the admission loop.
                let calls = std::cell::Cell::new(0);
                let demand_tx = std::cell::RefCell::new(demand_tx.take());
                let lease = h.visibility.acquire_with(
                    &h.backend,
                    0,
                    "a",
                    LeaseKind::Viewer,
                    h.visibility.now() + ADMISSION_BUDGET,
                    || {
                        calls.set(calls.get() + 1);
                        if calls.get() == 2 {
                            demand_tx.borrow_mut().take().unwrap().send(()).unwrap();
                        }
                        true
                    },
                );
                acquired_tx.send(lease).unwrap();
            });
            demand_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(matches!(
                acquired_rx.try_recv(),
                Err(mpsc::TryRecvError::Empty)
            ));
            resume.send(()).unwrap();
            let lease = acquired_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap();
            viewer.join().unwrap();
            worker.join().unwrap();
            assert_eq!(
                h.backend.take_calls(),
                [
                    Call::Pages,
                    Call::Set(1, Bounds::Minimized),
                    Call::Set(1, Bounds::Normal),
                    Call::Read(1)
                ]
            );
            drop(lease);
        });
    }

    #[test]
    fn reconnect_quarantines_late_hide_despite_normal_readback_and_admits_unaffected_window() {
        let h = Harness::new();
        h.backend.add("a", 1);
        h.tick(0);
        h.advance(DISCOVERY_GRACE);
        let (pause, entered, resume) = pause();
        *h.backend.pause_minimize.lock().unwrap() = Some(pause);
        *h.backend.minimize_error.lock().unwrap() = Some(Failure::Unavailable);
        thread::scope(|scope| {
            let old_tick = scope.spawn(|| h.tick(0));
            entered.recv_timeout(Duration::from_secs(2)).unwrap();
            let (done_tx, done_rx) = mpsc::channel();
            let visibility = h.visibility.clone();
            let reconnected = scope.spawn(move || {
                visibility.before_reconnect();
                visibility.reconnect(1);
                done_tx.send(()).unwrap();
            });
            let completed_with_old_call_pending = done_rx.recv_timeout(Duration::from_millis(500));
            if completed_with_old_call_pending.is_err() {
                resume.send(()).unwrap();
                panic!("reconnect waited for the old minimize");
            }
            reconnected.join().unwrap();
            h.backend.take_calls();
            h.refuse(0, "a", LeaseKind::Viewer);
            h.refuse(1, "a", LeaseKind::Viewer);
            assert_eq!(
                h.backend.take_calls(),
                [
                    Call::Lookup("a".into()),
                    Call::Set(1, Bounds::Normal),
                    Call::Read(1)
                ]
            );
            h.backend.add("unaffected", 2);
            let unaffected = h.acquire(1, "unaffected", LeaseKind::Viewer).unwrap();
            assert_eq!(
                h.backend.take_calls(),
                [
                    Call::Lookup("unaffected".into()),
                    Call::Set(2, Bounds::Normal),
                    Call::Read(2)
                ]
            );
            resume.send(()).unwrap();
            old_tick.join().unwrap();
            assert_eq!(h.backend.windows.lock().unwrap()[&1], Bounds::Minimized);
            h.refuse(1, "a", LeaseKind::Viewer);
            h.visibility.before_reconnect();
            h.visibility.reconnect(2);
            h.refuse(2, "a", LeaseKind::Viewer);
            assert!(h.acquire(2, "unaffected", LeaseKind::Viewer).is_ok());
            drop(unaffected);
        });
    }

    #[test]
    fn reconnect_does_not_quarantine_a_provably_unsent_hide() {
        let h = Harness::new();
        h.backend.add("a", 1);
        h.tick(0);
        h.advance(DISCOVERY_GRACE);
        let unsent = CommandTimeout {
            method: "Browser.setWindowBounds",
            effect_unknown: false,
        };
        let unknown = CommandTimeout {
            method: "Browser.setWindowBounds",
            effect_unknown: true,
        };
        assert_eq!(
            Failure::classify(None, Some(&unknown)),
            Failure::Unavailable
        );
        *h.backend.minimize_error.lock().unwrap() = Some(Failure::classify(None, Some(&unsent)));
        h.tick(0);
        h.visibility.before_reconnect();
        h.visibility.reconnect(1);
        assert!(h.acquire(1, "a", LeaseKind::Viewer).is_ok());
    }

    #[test]
    fn reconnect_does_not_quarantine_an_acknowledged_old_hide() {
        let h = Harness::new();
        h.backend.add("a", 1);
        h.tick(0);
        h.advance(DISCOVERY_GRACE);
        h.tick(0);
        assert!(h
            .backend
            .take_calls()
            .contains(&Call::Set(1, Bounds::Minimized)));
        h.visibility.before_reconnect();
        h.visibility.reconnect(1);
        let lease = h.acquire(1, "a", LeaseKind::Viewer).unwrap();
        assert_eq!(
            h.backend.take_calls(),
            [
                Call::Lookup("a".into()),
                Call::Set(1, Bounds::Normal),
                Call::Read(1)
            ]
        );
        drop(lease);
    }

    #[test]
    fn late_old_ack_requires_normal_confirmation_after_settlement() {
        let h = Harness::new();
        h.backend.add("a", 1);
        h.tick(0);
        h.advance(DISCOVERY_GRACE);
        let (pause, entered, resume) = pause();
        *h.backend.pause_minimize.lock().unwrap() = Some(pause);
        thread::scope(|scope| {
            let old_tick = scope.spawn(|| h.tick(0));
            entered.recv_timeout(Duration::from_secs(2)).unwrap();
            h.visibility.before_reconnect();
            h.visibility.reconnect(1);
            h.refuse(1, "a", LeaseKind::Viewer);
            resume.send(()).unwrap();
            old_tick.join().unwrap();
        });
        h.backend.take_calls();
        assert!(h.acquire(1, "a", LeaseKind::Viewer).is_ok());
        assert_eq!(
            h.backend.take_calls(),
            [Call::Set(1, Bounds::Normal), Call::Read(1)]
        );
    }

    #[test]
    fn reconnect_remembers_a_timed_out_old_hide_even_after_same_socket_recovery() {
        let h = Harness::new();
        h.backend.add("a", 1);
        h.tick(0);
        h.advance(DISCOVERY_GRACE);
        *h.backend.minimize_error.lock().unwrap() = Some(Failure::Unavailable);
        h.tick(0);
        let old_lease = h.acquire(0, "a", LeaseKind::Viewer).unwrap();
        assert_eq!(h.backend.windows.lock().unwrap()[&1], Bounds::Normal);
        h.visibility.before_reconnect();
        h.visibility.reconnect(1);
        h.refuse(1, "a", LeaseKind::Viewer);
        drop(old_lease);
    }

    #[test]
    fn new_epoch_denies_failed_assertion_despite_visible_bounds_and_non_normal_readback() {
        let h = Harness::new();
        h.backend.add("a", 1);
        h.visibility.before_reconnect();
        h.visibility.reconnect(1);
        h.backend
            .normal_results
            .lock()
            .unwrap()
            .extend([Err(Failure::Rejected), Err(Failure::Unavailable)]);
        h.refuse(1, "a", LeaseKind::Viewer);
        assert_eq!(
            h.backend.take_calls(),
            [
                Call::Lookup("a".into()),
                Call::Set(1, Bounds::Normal),
                Call::Set(1, Bounds::Normal)
            ]
        );
        h.advance(BACKOFF);
        h.backend
            .read_results
            .lock()
            .unwrap()
            .extend([Ok(Bounds::Maximized), Ok(Bounds::Maximized)]);
        h.refuse(1, "a", LeaseKind::Viewer);
        assert_eq!(
            h.backend.take_calls(),
            [
                Call::Set(1, Bounds::Normal),
                Call::Read(1),
                Call::Set(1, Bounds::Normal),
                Call::Read(1)
            ]
        );
        h.advance(BACKOFF);
        assert!(h.acquire(1, "a", LeaseKind::Viewer).is_ok());
    }

    #[test]
    fn due_minimize_refreshes_even_unexpired_inventory_before_writing() {
        let h = Harness::new();
        h.backend.add("known", 1);
        h.tick(0);
        h.advance(DISCOVERY_GRACE - Duration::from_millis(100));
        h.tick(0);
        h.backend.take_calls();

        h.backend.unresolved("new-page", Failure::Unavailable);
        h.advance(Duration::from_millis(100));
        h.tick(0);
        assert_eq!(
            h.backend.take_calls(),
            [Call::Pages, Call::Lookup("new-page".into())]
        );
    }

    #[test]
    fn unresolved_membership_refuses_admission_and_blocks_all_new_minimization() {
        let h = Harness::new();
        h.backend.add("known", 1);
        h.backend.unresolved("unknown", Failure::Unavailable);
        h.refuse(0, "unknown", LeaseKind::Operation);
        h.tick(0);
        h.advance(DISCOVERY_GRACE);
        h.tick(0);
        assert!(!h
            .backend
            .take_calls()
            .iter()
            .any(|call| matches!(call, Call::Set(..))));
        h.backend.add("unknown", 1);
        h.advance(BACKOFF);
        h.tick(0);
        assert!(h
            .backend
            .take_calls()
            .contains(&Call::Set(1, Bounds::Minimized)));
    }

    #[test]
    fn unsupported_lookup_stops_new_hides_and_recovers_previous_hide() {
        let h = Harness::new();
        h.backend.add("old", 1);
        h.tick(0);
        h.advance(DISCOVERY_GRACE);
        h.tick(0);
        assert!(h
            .backend
            .take_calls()
            .contains(&Call::Set(1, Bounds::Minimized)));
        h.backend.unresolved("unknown", Failure::Unsupported);
        h.refuse(0, "unknown", LeaseKind::Viewer);
        h.tick(0);
        assert_eq!(
            h.backend.take_calls(),
            [
                Call::Lookup("unknown".into()),
                Call::Pages,
                Call::Set(1, Bounds::Normal),
                Call::Read(1)
            ]
        );
        h.backend.add("unknown", 2);
        h.advance(BACKOFF + DISCOVERY_GRACE);
        h.tick(0);
        assert!(!h
            .backend
            .take_calls()
            .iter()
            .any(|call| matches!(call, Call::Set(..))));
        assert!(h.acquire(0, "old", LeaseKind::Viewer).is_ok());
    }

    #[test]
    fn unsupported_write_does_not_attempt_another_hide() {
        let h = Harness::new();
        h.backend.add("a", 1);
        h.backend.add("b", 2);
        h.tick(0);
        h.backend.take_calls();
        h.advance(DISCOVERY_GRACE);
        *h.backend.minimize_error.lock().unwrap() = Some(Failure::Unsupported);
        h.tick(0);
        h.advance(BACKOFF);
        h.tick(0);
        let calls = h.backend.take_calls();
        assert_eq!(
            calls
                .iter()
                .filter(|call| matches!(call, Call::Set(_, Bounds::Minimized)))
                .count(),
            1
        );
        assert!(h.acquire(0, "a", LeaseKind::Viewer).is_ok());
        assert!(h.acquire(0, "b", LeaseKind::Viewer).is_ok());
    }

    #[test]
    fn close_does_not_carry_leases_to_a_reused_window_id() {
        let h = Harness::new();
        h.backend.add("old", 1);
        let old = h.acquire(0, "old", LeaseKind::Operation).unwrap();
        h.backend.targets.lock().unwrap().remove("old");
        h.visibility.close("old");
        h.backend.add("new", 1);
        h.tick(0);
        drop(old);
        h.advance(DISCOVERY_GRACE);
        h.tick(0);
        assert!(h
            .backend
            .take_calls()
            .contains(&Call::Set(1, Bounds::Minimized)));
    }

    #[test]
    fn bounded_tick_reserves_only_current_lookup_and_other_controller_makes_progress() {
        let a = Harness::new();
        let b = Harness::new();
        for i in 0..RESOLVES_PER_TICK + 3 {
            a.backend.add(&i.to_string(), i as WindowId + 1);
        }
        b.backend.add("other", 1);
        b.tick(0);
        b.backend.take_calls();
        b.advance(DISCOVERY_GRACE);
        let (pause, entered, resume) = pause();
        *a.backend.pause_lookup.lock().unwrap() = Some(pause);
        thread::scope(|scope| {
            let worker = scope.spawn(|| a.tick(0));
            entered.recv_timeout(Duration::from_secs(2)).unwrap();
            let first = a.backend.take_calls();
            let [Call::Pages, Call::Lookup(target)] = first.as_slice() else {
                panic!("{first:?}")
            };
            let other = if target == "0" { "1" } else { "0" };
            assert!(a.acquire(0, other, LeaseKind::Viewer).is_ok());
            assert!(a.visibility.next_tick().is_none());
            b.tick(0);
            assert!(b
                .backend
                .take_calls()
                .contains(&Call::Set(1, Bounds::Minimized)));
            resume.send(()).unwrap();
            worker.join().unwrap();
        });
        let calls = a.backend.take_calls();
        assert_eq!(
            calls
                .iter()
                .filter(|call| matches!(call, Call::Lookup(_)))
                .count(),
            RESOLVES_PER_TICK
        );
        assert!(!calls.iter().any(|call| matches!(call, Call::Pages)));
    }
}
