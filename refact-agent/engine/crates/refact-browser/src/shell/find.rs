use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use headless_chrome::browser::transport::CommandDeadlineGuard;

use headless_chrome::protocol::cdp::types::Event;
use headless_chrome::protocol::cdp::{CSS, DOM};
use headless_chrome::Tab;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::events::ShellEvent;
use super::oopif::{self, frames as page_frames};
use super::page_scripts::{frame_vanished, live_owner, next_id, parse_report, PageScript, PerEpoch};
use super::TabInstall;
use crate::{BindingCall, RuntimeOwnership, WorldManager};

pub const MAX_QUERY_CHARS: usize = 1000;
pub const MAX_MATCHES: usize = 1000;
const MAX_RECTS: usize = 200;
const REPORT_NAME: &str = "shell-find";
const SCRIPT: PageScript = PageScript::new(include_str!("scripts/find.js"));
const HIGHLIGHT_CSS: &str = "::highlight(refact-find){background-color:rgb(255,225,77);color:rgb(0,0,0)}::highlight(refact-find-active){background-color:rgb(255,150,50);color:rgb(0,0,0)}";

static STATES: PerEpoch<RuntimeOwnership, FindState> = PerEpoch::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindAction {
    Find,
    Next,
    Prev,
    Clear,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindRequest {
    pub query: String,
    pub match_case: bool,
    pub whole_word: bool,
    pub action: FindAction,
    pub find_seq: u64,
}

impl FindRequest {
    pub fn validate(&self) -> Result<(), String> {
        if self.query.chars().count() > MAX_QUERY_CHARS {
            return Err(format!(
                "query must be at most {MAX_QUERY_CHARS} characters"
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FindRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FindReply {
    pub find_seq: u64,
    pub matches: usize,
    pub active: usize,
    pub capped: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub rects: Vec<FindRect>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Summary {
    matches: usize,
    active: usize,
    capped: bool,
}

const NOTHING: Summary = Summary {
    matches: 0,
    active: 0,
    capped: false,
};

#[derive(Debug, Clone, PartialEq, Eq)]
struct FrameCount {
    frame: String,
    matches: usize,
    capped: bool,
    highlighted: bool,
    paint_limit: usize,
    reported: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Session {
    id: String,
    query: String,
    match_case: bool,
    whole_word: bool,
    find_seq: u64,
    frames: Vec<FrameCount>,
    active: Option<(usize, usize)>,
    stale: bool,
}

impl Session {
    fn new(id: String, request: &FindRequest, frames: &[String]) -> Self {
        Self {
            id,
            query: request.query.clone(),
            match_case: request.match_case,
            whole_word: request.whole_word,
            find_seq: request.find_seq,
            frames: frames
                .iter()
                .map(|frame| FrameCount {
                    frame: frame.clone(),
                    matches: 0,
                    capped: false,
                    highlighted: false,
                    paint_limit: 0,
                    reported: false,
                })
                .collect(),
            active: None,
            stale: false,
        }
    }

    fn counted(&self) -> usize {
        self.frames.iter().map(|frame| frame.matches).sum()
    }

    fn total(&self) -> usize {
        self.counted().min(MAX_MATCHES)
    }

    fn capped(&self) -> bool {
        self.counted() > MAX_MATCHES || self.frames.iter().any(|frame| frame.capped)
    }

    fn number(&self) -> usize {
        match self.active {
            Some((frame, local)) if self.frames.get(frame).is_some_and(|f| local < f.matches) => {
                let number = self.frames[..frame]
                    .iter()
                    .map(|frame| frame.matches)
                    .sum::<usize>()
                    + local
                    + 1;
                if number <= MAX_MATCHES {
                    number
                } else {
                    0
                }
            }
            _ => 0,
        }
    }

    fn summary(&self) -> Summary {
        Summary {
            matches: self.total(),
            active: self.number(),
            capped: self.capped(),
        }
    }

    fn locate(&self, number: usize) -> Option<(usize, usize)> {
        if number > MAX_MATCHES {
            return None;
        }
        let mut rest = number.checked_sub(1)?;
        for (index, frame) in self.frames.iter().enumerate() {
            if rest < frame.matches {
                return Some((index, rest));
            }
            rest -= frame.matches;
        }
        None
    }

    fn step(&self, forward: bool) -> usize {
        let total = self.total();
        match (total, self.number(), forward) {
            (0, _, _) => 0,
            (_, 0, true) => 1,
            (total, 0, false) => total,
            (total, current, true) => current % total + 1,
            (total, 1, false) => total,
            (_, current, false) => current - 1,
        }
    }

    fn reusable(&self, request: &FindRequest, frames: &[String]) -> bool {
        !self.stale
            && self.query == request.query
            && self.match_case == request.match_case
            && self.whole_word == request.whole_word
            && self.frames.len() == frames.len()
            && self
                .frames
                .iter()
                .zip(frames)
                .all(|(count, id)| &count.frame == id)
    }

    fn fallback(&self) -> bool {
        self.frames
            .iter()
            .any(|frame| frame.matches > 0 && !frame.highlighted)
    }

    fn apply_start(&mut self, index: usize, matches: usize, capped: bool, highlighted: bool) {
        let frame = &mut self.frames[index];
        if frame.reported {
            return;
        }
        frame.matches = matches;
        frame.capped = capped;
        frame.highlighted = highlighted;
    }

    fn apply_report(&mut self, frame: &str, matches: usize, active: usize, capped: bool) -> bool {
        let Some(index) = self.frames.iter().position(|count| count.frame == frame) else {
            return false;
        };
        let count = &mut self.frames[index];
        count.matches = matches;
        count.capped = capped;
        count.reported = true;
        if self.active.is_some_and(|(holder, _)| holder == index) {
            self.active = (active > 0).then(|| (index, active - 1));
        }
        true
    }

    fn forget_frame(&mut self, frame: &str) -> bool {
        let Some(index) = self.frames.iter().position(|count| count.frame == frame) else {
            return false;
        };
        let count = &mut self.frames[index];
        count.matches = 0;
        count.capped = false;
        if self.active.is_some_and(|(holder, _)| holder == index) {
            self.active = None;
        }
        self.stale = true;
        true
    }
}

#[derive(Deserialize)]
struct Report {
    session: String,
    frame: String,
    matches: usize,
    active: usize,
    capped: bool,
}

#[derive(Deserialize)]
struct Started {
    matches: usize,
    capped: bool,
    highlight: bool,
    styled: bool,
}

impl Started {
    fn nothing() -> Self {
        Self {
            matches: 0,
            capped: false,
            highlight: true,
            styled: true,
        }
    }
}

#[derive(Deserialize)]
struct Activated {
    ok: bool,
    matches: usize,
}

#[derive(Default)]
struct FindState {
    sessions: Mutex<HashMap<String, Session>>,
    watched: Mutex<Vec<Weak<Tab>>>,
    rebalance_lock: Mutex<()>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn state(ownership: &Arc<RuntimeOwnership>, world: &WorldManager) -> Arc<FindState> {
    STATES.get_or_init(ownership, |epoch| {
        let state = Arc::new(FindState::default());
        let weak = Arc::downgrade(ownership);
        let shared = state.clone();
        world.register_binding_callback(
            REPORT_NAME,
            Arc::new(move |call: BindingCall| shared.on_report(&weak, epoch, &call)),
        );
        state
    })
}

impl FindState {
    fn begin(&self, tab_id: &str, session: Session) {
        lock(&self.sessions).insert(tab_id.to_owned(), session);
    }

    fn remove(&self, tab_id: &str) -> Option<Session> {
        lock(&self.sessions).remove(tab_id)
    }

    fn with<R>(&self, tab_id: &str, id: &str, update: impl FnOnce(&mut Session) -> R) -> Option<R> {
        let mut sessions = lock(&self.sessions);
        sessions
            .get_mut(tab_id)
            .filter(|session| session.id == id)
            .map(update)
    }

    fn snapshot(&self, tab_id: &str, id: &str) -> Option<Session> {
        self.with(tab_id, id, |session| session.clone())
    }

    fn reusable(&self, tab_id: &str, request: &FindRequest, frames: &[String]) -> Option<Session> {
        let mut sessions = lock(&self.sessions);
        let session = sessions.get_mut(tab_id)?;
        if !session.reusable(request, frames) {
            return None;
        }
        session.find_seq = request.find_seq;
        Some(session.clone())
    }

    fn apply_report(&self, tab_id: &str, report: &Report) -> Option<(u64, Summary)> {
        let mut sessions = lock(&self.sessions);
        let session = sessions.get_mut(tab_id)?;
        if session.id != report.session {
            return None;
        }
        let before = session.summary();
        if !session.apply_report(&report.frame, report.matches, report.active, report.capped) {
            return None;
        }
        let after = session.summary();
        (before != after).then_some((session.find_seq, after))
    }

    fn forget(&self, tab_id: &str, frame: &str, main_frame: bool) -> Option<(u64, Summary)> {
        let mut sessions = lock(&self.sessions);
        if main_frame {
            return sessions
                .remove(tab_id)
                .map(|session| (session.find_seq, NOTHING));
        }
        let session = sessions.get_mut(tab_id)?;
        let before = session.summary();
        if !session.forget_frame(frame) {
            return None;
        }
        let after = session.summary();
        (before != after).then_some((session.find_seq, after))
    }

    fn on_report(&self, weak: &Weak<RuntimeOwnership>, epoch: u64, call: &BindingCall) {
        let Some(report) = parse_report::<Report>(call) else {
            return;
        };
        let Some(ownership) = live_owner(weak, epoch) else {
            return;
        };
        let update = self.apply_report(&call.tab_target_id, &report);
        self.rebalance_live(&call.tab_target_id, Some(&report.session));
        if let Some((find_seq, summary)) = update {
            publish(&ownership, epoch, &call.tab_target_id, find_seq, summary);
        }
    }

    fn on_page_event(
        &self,
        weak: &Weak<RuntimeOwnership>,
        tab_id: &str,
        epoch: u64,
        event: &Event,
    ) {
        let (frame, main_frame) = match event {
            Event::PageFrameNavigated(event) => (
                event.params.frame.id.as_str(),
                event.params.frame.parent_id.is_none(),
            ),
            Event::PageFrameDetached(event) => (event.params.frame_id.as_str(), false),
            _ => return,
        };
        let Some(ownership) = live_owner(weak, epoch) else {
            return;
        };
        let update = self.forget(tab_id, frame, main_frame);
        if !main_frame {
            self.rebalance_live(tab_id, None);
        }
        if let Some((find_seq, summary)) = update {
            publish(&ownership, epoch, tab_id, find_seq, summary);
        }
    }

    fn rebalance_live(&self, tab_id: &str, expected: Option<&str>) {
        let tab = lock(&self.watched)
            .iter()
            .filter_map(Weak::upgrade)
            .find(|tab| tab.get_target_id() == tab_id);
        if let Some(tab) = tab {
            oopif::with_world(&tab, |world| self.rebalance(world, &tab, expected));
        }
    }

    fn rebalance(&self, world: &WorldManager, tab: &Tab, expected: Option<&str>) {
        let _serial = lock(&self.rebalance_lock);
        let tab_id = tab.get_target_id();
        let Some(session) = lock(&self.sessions)
            .get(tab_id)
            .cloned()
            .filter(|session| expected.is_none_or(|id| session.id == id))
        else {
            return;
        };
        let _deadline = CommandDeadlineGuard::local(Instant::now() + Duration::from_secs(2));
        let mut room = MAX_MATCHES;
        let mut changes = Vec::new();
        for (index, frame) in session.frames.iter().enumerate() {
            let limit = room.min(frame.matches);
            room -= limit;
            if frame.paint_limit != limit {
                changes.push((limit > frame.paint_limit, index, limit));
            }
        }
        changes.sort_unstable();
        for (increase, index, limit) in changes {
            let frame = &session.frames[index].frame;
            let args = [json!(session.id), json!(limit)];
            match oopif::call_script(SCRIPT, world, tab, frame, "paintLimit", &args) {
                Ok(_) => {
                    self.with(tab_id, &session.id, |current| {
                        current.frames[index].paint_limit = limit
                    });
                }
                Err(error) if !increase && !frame_vanished(&error) => break,
                Err(_) => {}
            }
        }
    }

    fn watch(&self, tab: &Arc<Tab>) -> bool {
        let mut watched = lock(&self.watched);
        watched.retain(|weak| weak.strong_count() > 0);
        if watched
            .iter()
            .any(|weak| std::ptr::eq(weak.as_ptr(), Arc::as_ptr(tab)))
        {
            return false;
        }
        watched.push(Arc::downgrade(tab));
        true
    }
}

fn publish(
    ownership: &RuntimeOwnership,
    epoch: u64,
    tab_id: &str,
    find_seq: u64,
    summary: Summary,
) {
    if let Some(events) = ownership.shell_events() {
        events.publish_in_epoch(
            epoch,
            ShellEvent::FindUpdated {
                tab_id: tab_id.to_owned(),
                find_seq,
                matches: summary.matches,
                active: summary.active,
                capped: summary.capped,
            },
        );
    }
}

pub(super) fn child_report(
    ownership: &Arc<RuntimeOwnership>,
    epoch: u64,
    frame: &str,
    call: &BindingCall,
) {
    let Some(report) = parse_report::<Report>(call).filter(|report| report.frame == frame) else {
        return;
    };
    let Some(state) = STATES.get(ownership, epoch) else {
        return;
    };
    let update = state.apply_report(&call.tab_target_id, &report);
    state.rebalance_live(&call.tab_target_id, Some(&report.session));
    if let Some((find_seq, summary)) = update {
        publish(ownership, epoch, &call.tab_target_id, find_seq, summary);
    }
}

pub(super) fn child_frame_gone(
    ownership: &Arc<RuntimeOwnership>,
    epoch: u64,
    tab_id: &str,
    frame: &str,
) {
    let Some(state) = STATES.get(ownership, epoch) else {
        return;
    };
    let update = state.forget(tab_id, frame, false);
    state.rebalance_live(tab_id, None);
    if let Some((find_seq, summary)) = update {
        publish(ownership, epoch, tab_id, find_seq, summary);
    }
}

pub fn install(context: &TabInstall<'_>) -> Result<(), String> {
    let state = state(context.ownership, context.world);
    if !state.watch(context.tab) {
        return Ok(());
    }
    let tab_id = context.tab.get_target_id().to_string();
    let weak = Arc::downgrade(context.ownership);
    let epoch = context.epoch;
    context
        .tab
        .add_event_listener(Arc::new(move |event: &Event| {
            state.on_page_event(&weak, &tab_id, epoch, event)
        }))
        .map(|_| ())
        .map_err(|error| format!("Failed to watch the page for find-in-page cleanup: {error}"))
}

pub fn run(
    ownership: &Arc<RuntimeOwnership>,
    world: &WorldManager,
    tab: &Tab,
    request: &FindRequest,
) -> Result<FindReply, String> {
    request.validate()?;
    let state = state(ownership, world);
    let tab_id = tab.get_target_id().to_string();
    let outcome = execute(&state, world, tab, &tab_id, request);
    if outcome.is_err() {
        state.remove(&tab_id);
        stop_everywhere(world, tab);
    }
    outcome
}

fn execute(
    state: &FindState,
    world: &WorldManager,
    tab: &Tab,
    tab_id: &str,
    request: &FindRequest,
) -> Result<FindReply, String> {
    if request.action == FindAction::Clear || request.query.is_empty() {
        if state.remove(tab_id).is_some() {
            stop_everywhere(world, tab);
        }
        return Ok(reply_of(None, request.find_seq, Vec::new()));
    }
    let frames = page_frames(tab)?;
    if request.action != FindAction::Find {
        if let Some(session) = state.reusable(tab_id, request, &frames) {
            if let Some(reply) = cycle(state, world, tab, tab_id, session, request)? {
                return Ok(reply);
            }
        }
    }
    search(state, world, tab, tab_id, &frames, request)
}

fn reply_of(session: Option<&Session>, find_seq: u64, rects: Vec<FindRect>) -> FindReply {
    let summary = session.map_or(NOTHING, Session::summary);
    FindReply {
        find_seq,
        matches: summary.matches,
        active: summary.active,
        capped: summary.capped,
        rects,
    }
}

fn finish(
    state: &FindState,
    world: &WorldManager,
    tab: &Tab,
    tab_id: &str,
    id: &str,
    find_seq: u64,
) -> FindReply {
    state.rebalance(world, tab, Some(id));
    let Some(session) = state.snapshot(tab_id, id) else {
        return reply_of(None, find_seq, Vec::new());
    };
    let rects = if session.fallback() {
        fallback_rects(world, tab, &session)
    } else {
        Vec::new()
    };
    reply_of(Some(&session), session.find_seq, rects)
}

fn stop_everywhere(world: &WorldManager, tab: &Tab) {
    let Ok(frames) = page_frames(tab) else {
        return;
    };
    for frame in frames {
        if let Err(error) = oopif::call_script(SCRIPT, world, tab, &frame, "stop", &[]) {
            tracing::debug!(%frame, %error, "Find-in-page cleanup skipped a frame");
        }
    }
}

fn search(
    state: &FindState,
    world: &WorldManager,
    tab: &Tab,
    tab_id: &str,
    frames: &[String],
    request: &FindRequest,
) -> Result<FindReply, String> {
    let id = next_id("find-");
    state.begin(tab_id, Session::new(id.clone(), request, frames));
    let mut unstyled = Vec::new();
    for (index, frame) in frames.iter().enumerate() {
        let started = start_frame(world, tab, frame, &id, request, MAX_MATCHES, index > 0)?;
        let highlighted = started.highlight && started.styled;
        if started.highlight && !started.styled {
            unstyled.push(index);
        }
        state.with(tab_id, &id, |session| {
            session.apply_start(index, started.matches, started.capped, highlighted)
        });
    }
    if !unstyled.is_empty() {
        style_frames(state, world, tab, tab_id, &id, frames, &unstyled);
    }
    let target = if request.action == FindAction::Prev {
        state
            .with(tab_id, &id, |session| session.total())
            .unwrap_or(0)
    } else {
        1
    };
    activate(state, world, tab, tab_id, &id, target)?;
    Ok(finish(state, world, tab, tab_id, &id, request.find_seq))
}

fn start_frame(
    world: &WorldManager,
    tab: &Tab,
    frame: &str,
    id: &str,
    request: &FindRequest,
    room: usize,
    tolerate_loss: bool,
) -> Result<Started, String> {
    let args = [
        json!(id),
        json!(frame),
        json!(request.query),
        json!(request.match_case),
        json!(request.whole_word),
        json!(room),
        json!(true),
    ];
    let started = oopif::call_script(SCRIPT, world, tab, frame, "start", &args).and_then(|value| {
        serde_json::from_value::<Started>(value)
            .map_err(|error| format!("Find-in-page script returned an unexpected result: {error}"))
    });
    match started {
        Err(error) if tolerate_loss => {
            if !frame_vanished(&error) {
                tracing::debug!(%frame, %error, "Find-in-page skipped a frame");
            }
            Ok(Started::nothing())
        }
        other => other,
    }
}

fn style_frames(
    state: &FindState,
    world: &WorldManager,
    tab: &Tab,
    tab_id: &str,
    id: &str,
    frames: &[String],
    unstyled: &[usize],
) {
    let mut sessions: Vec<(oopif::FrameRoute, Vec<usize>)> = Vec::new();
    for &index in unstyled {
        let route = oopif::route(tab, &frames[index]);
        if let Some((_, indices)) = sessions
            .iter_mut()
            .find(|(other, _)| route.same_renderer(other))
        {
            indices.push(index);
        } else {
            sessions.push((route, vec![index]));
        }
    }
    for (route, indices) in sessions {
        let enabled = route
            .call(
                tab,
                DOM::Enable {
                    include_whitespace: None,
                },
            )
            .and_then(|_| route.call(tab, CSS::Enable(None)));
        match enabled {
            Ok(_) => {
                for index in indices {
                    if let Err(error) = create_sheet(&route, tab, &frames[index]) {
                        tracing::debug!(frame = %frames[index], %error, "Find-in-page highlight style is unavailable");
                    }
                }
                let _ = route.call(tab, CSS::Disable(None));
            }
            Err(error) => tracing::debug!(%error, "Find-in-page highlights are unavailable"),
        }
        let _ = route.call(tab, DOM::Disable(None));
    }
    for &index in unstyled {
        let styled = oopif::call_script(SCRIPT, world, tab, &frames[index], "styled", &[])
            .ok()
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        state.with(tab_id, id, |session| {
            session.frames[index].highlighted = styled
        });
    }
}

fn create_sheet(route: &oopif::FrameRoute, tab: &Tab, frame: &str) -> Result<(), String> {
    let sheet = route
        .call(
            tab,
            CSS::CreateStyleSheet {
                frame_id: frame.to_owned(),
                force: None,
            },
        )
        .map_err(|error| error.to_string())?
        .style_sheet_id;
    route
        .call(
            tab,
            CSS::SetStyleSheetText {
                style_sheet_id: sheet,
                text: HIGHLIGHT_CSS.to_owned(),
            },
        )
        .map(|_| ())
        .map_err(|error| error.to_string())
}

fn cycle(
    state: &FindState,
    world: &WorldManager,
    tab: &Tab,
    tab_id: &str,
    session: Session,
    request: &FindRequest,
) -> Result<Option<FindReply>, String> {
    let target = session.step(request.action != FindAction::Prev);
    if target == 0 {
        return Ok(Some(finish(
            state,
            world,
            tab,
            tab_id,
            &session.id,
            request.find_seq,
        )));
    }
    let Some((frame_index, local)) = session.locate(target) else {
        return Ok(None);
    };
    let frame = &session.frames[frame_index];
    let args = [json!(session.id), json!(local)];
    let activated = match oopif::call_script(SCRIPT, world, tab, &frame.frame, "activate", &args) {
        Ok(value) => serde_json::from_value::<Activated>(value).map_err(|error| {
            format!("Find-in-page script returned an unexpected result: {error}")
        })?,
        Err(error) if frame_vanished(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    if !activated.ok || activated.matches != frame.matches {
        return Ok(None);
    }
    if let Some((previous, _)) = session
        .active
        .filter(|(previous, _)| *previous != frame_index)
    {
        let name = &session.frames[previous].frame;
        if let Err(error) =
            oopif::call_script(SCRIPT, world, tab, name, "deactivate", &[json!(session.id)])
        {
            tracing::debug!(frame = %name, %error, "Find-in-page could not clear the previous match");
        }
    }
    oopif::reveal(tab, &frame.frame);
    state.with(tab_id, &session.id, |held| {
        held.active = Some((frame_index, local))
    });
    Ok(Some(finish(
        state,
        world,
        tab,
        tab_id,
        &session.id,
        request.find_seq,
    )))
}

fn activate(
    state: &FindState,
    world: &WorldManager,
    tab: &Tab,
    tab_id: &str,
    id: &str,
    number: usize,
) -> Result<(), String> {
    let Some(snapshot) = state.snapshot(tab_id, id) else {
        return Ok(());
    };
    let Some((frame_index, local)) = snapshot.locate(number) else {
        return Ok(());
    };
    let frame = &snapshot.frames[frame_index].frame;
    let value = oopif::call_script(
        SCRIPT,
        world,
        tab,
        frame,
        "activate",
        &[json!(id), json!(local)],
    )?;
    let activated: Activated = serde_json::from_value(value)
        .map_err(|error| format!("Find-in-page script returned an unexpected result: {error}"))?;
    if activated.ok {
        oopif::reveal(tab, frame);
        state.with(tab_id, id, |held| held.active = Some((frame_index, local)));
    }
    Ok(())
}

fn fallback_rects(world: &WorldManager, tab: &Tab, session: &Session) -> Vec<FindRect> {
    let mut rects = Vec::new();
    for count in session
        .frames
        .iter()
        .filter(|count| count.matches > 0 && !count.highlighted)
    {
        let mut found = oopif::call_script(
            SCRIPT,
            world,
            tab,
            &count.frame,
            "rects",
            &[json!(session.id)],
        )
        .ok()
        .and_then(|value| serde_json::from_value::<Vec<FindRect>>(value).ok())
        .unwrap_or_default();
        if oopif::map_rects(world, tab, &count.frame, &mut found).is_ok() {
            rects.extend(found);
        }
        if rects.len() >= MAX_RECTS {
            rects.truncate(MAX_RECTS);
            break;
        }
    }
    rects
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(counts: &[usize]) -> Session {
        let frames: Vec<String> = (0..counts.len())
            .map(|index| format!("frame-{index}"))
            .collect();
        let mut session = Session::new("find-1".into(), &request(FindAction::Find), &frames);
        session.find_seq = 7;
        for (frame, matches) in session.frames.iter_mut().zip(counts) {
            frame.matches = *matches;
            frame.highlighted = true;
        }
        session
    }

    fn request(action: FindAction) -> FindRequest {
        FindRequest {
            query: "kiwi".into(),
            match_case: false,
            whole_word: false,
            action,
            find_seq: 8,
        }
    }

    fn frames(count: usize) -> Vec<String> {
        (0..count).map(|index| format!("frame-{index}")).collect()
    }

    fn report(session: &str, frame: &str, matches: usize, active: usize) -> Report {
        Report {
            session: session.into(),
            frame: frame.into(),
            matches,
            active,
            capped: false,
        }
    }

    #[test]
    fn query_length_counts_characters_not_bytes() {
        let mut find = request(FindAction::Find);
        find.query = "ключ".repeat(250);
        assert!(find.query.len() > MAX_QUERY_CHARS);
        assert_eq!(find.validate(), Ok(()));
        find.query.push('x');
        assert!(find.validate().unwrap_err().contains("at most 1000"));
    }

    #[test]
    fn actions_use_the_contract_spelling() {
        for (wire, action) in [
            ("find", FindAction::Find),
            ("next", FindAction::Next),
            ("prev", FindAction::Prev),
            ("clear", FindAction::Clear),
        ] {
            let parsed: FindAction = serde_json::from_value(json!(wire)).unwrap();
            assert_eq!(parsed, action);
        }
        assert!(serde_json::from_value::<FindAction>(json!("previous")).is_err());
        assert!(serde_json::from_value::<FindAction>(json!("Find")).is_err());
    }

    #[test]
    fn global_numbers_follow_frame_order() {
        let mut found = session(&[3, 0, 2]);
        assert_eq!(found.total(), 5);
        assert_eq!(found.locate(1), Some((0, 0)));
        assert_eq!(found.locate(3), Some((0, 2)));
        assert_eq!(found.locate(4), Some((2, 0)));
        assert_eq!(found.locate(5), Some((2, 1)));
        assert_eq!(found.locate(6), None);
        assert_eq!(found.locate(0), None);
        found.active = Some((2, 1));
        assert_eq!(found.number(), 5);
        found.active = Some((2, 2));
        assert_eq!(found.number(), 0);
    }

    #[test]
    fn stepping_wraps_in_both_directions_and_starts_from_the_ends() {
        let mut found = session(&[2, 2]);
        assert_eq!(found.step(true), 1);
        assert_eq!(found.step(false), 4);
        found.active = Some((0, 0));
        assert_eq!(found.step(true), 2);
        assert_eq!(found.step(false), 4);
        found.active = Some((1, 1));
        assert_eq!(found.step(true), 1);
        assert_eq!(found.step(false), 3);
        assert_eq!(session(&[0]).step(true), 0);
        assert_eq!(session(&[0]).step(false), 0);
    }

    #[test]
    fn a_report_from_another_frame_keeps_the_active_match_but_shifts_its_number() {
        let mut found = session(&[2, 3]);
        found.active = Some((1, 1));
        assert_eq!(found.number(), 4);
        assert!(found.apply_report("frame-0", 4, 0, false));
        assert_eq!(found.active, Some((1, 1)));
        assert_eq!(found.number(), 6);
        assert!(!found.apply_report("unknown", 1, 0, false));
    }

    #[test]
    fn the_active_frame_report_moves_or_drops_the_active_match() {
        let mut found = session(&[2, 3]);
        found.active = Some((1, 1));
        assert!(found.apply_report("frame-1", 4, 3, false));
        assert_eq!(found.active, Some((1, 2)));
        assert!(found.apply_report("frame-1", 1, 0, false));
        assert_eq!(found.active, None);
        assert_eq!(found.summary().active, 0);
    }

    #[test]
    fn a_start_snapshot_never_overwrites_a_newer_report_for_its_frame() {
        let mut found = session(&[0, 0]);
        assert!(found.apply_report("frame-0", 5, 0, false));
        found.apply_start(0, 3, false, true);
        found.apply_start(1, 2, true, false);
        assert_eq!(found.frames[0].matches, 5);
        assert_eq!(found.frames[1].matches, 2);
        assert!(found.frames[1].capped);
        assert!(!found.frames[1].highlighted);
    }

    #[test]
    fn forgetting_a_frame_zeroes_it_and_forces_a_rescan() {
        let mut found = session(&[2, 3]);
        found.active = Some((1, 0));
        assert!(found.forget_frame("frame-1"));
        assert_eq!(found.total(), 2);
        assert_eq!(found.active, None);
        assert!(found.stale);
        assert!(!found.reusable(&request(FindAction::Next), &frames(2)));
    }

    #[test]
    fn a_session_is_reused_only_for_the_same_query_options_and_frames() {
        let found = session(&[1, 1]);
        assert!(found.reusable(&request(FindAction::Next), &frames(2)));
        let mut other = request(FindAction::Next);
        other.query = "kiwis".into();
        assert!(!found.reusable(&other, &frames(2)));
        other = request(FindAction::Next);
        other.match_case = true;
        assert!(!found.reusable(&other, &frames(2)));
        other = request(FindAction::Next);
        other.whole_word = true;
        assert!(!found.reusable(&other, &frames(2)));
        assert!(!found.reusable(&request(FindAction::Next), &frames(1)));
        let swapped = vec!["frame-1".to_owned(), "frame-0".to_owned()];
        assert!(!found.reusable(&request(FindAction::Next), &swapped));
    }

    #[test]
    fn reusing_a_session_adopts_the_new_sequence_number() {
        let state = FindState::default();
        state.begin("tab", session(&[1]));
        let mut next = request(FindAction::Next);
        next.find_seq = 11;
        assert_eq!(
            state.reusable("tab", &next, &frames(1)).unwrap().find_seq,
            11
        );
        next.query = "other".into();
        assert!(state.reusable("tab", &next, &frames(1)).is_none());
        assert!(state
            .reusable("elsewhere", &request(FindAction::Next), &frames(1))
            .is_none());
    }

    #[test]
    fn reports_update_only_the_current_session_and_only_on_change() {
        let state = FindState::default();
        let mut found = session(&[2, 1]);
        found.active = Some((0, 1));
        state.begin("tab", found);
        assert_eq!(
            state.apply_report("tab", &report("find-1", "frame-0", 3, 2)),
            Some((
                7,
                Summary {
                    matches: 4,
                    active: 2,
                    capped: false
                }
            ))
        );
        assert_eq!(
            state.apply_report("tab", &report("find-1", "frame-0", 3, 2)),
            None
        );
        assert_eq!(
            state.apply_report("tab", &report("old", "frame-0", 9, 1)),
            None
        );
        assert_eq!(
            state.apply_report("other", &report("find-1", "frame-0", 9, 1)),
            None
        );
    }

    #[test]
    fn navigation_clears_the_main_session_and_trims_a_subframe() {
        let state = FindState::default();
        let mut found = session(&[2, 3]);
        found.active = Some((0, 0));
        state.begin("tab", found);
        assert_eq!(
            state.forget("tab", "frame-1", false),
            Some((
                7,
                Summary {
                    matches: 2,
                    active: 1,
                    capped: false
                }
            ))
        );
        assert_eq!(state.forget("tab", "unrelated", false), None);
        assert_eq!(state.forget("tab", "frame-0", true), Some((7, NOTHING)));
        assert_eq!(state.forget("tab", "frame-0", true), None);
    }

    #[test]
    fn sessions_are_matched_by_id_so_a_replaced_search_ignores_old_updates() {
        let state = FindState::default();
        state.begin("tab", session(&[1]));
        let mut newer = session(&[4]);
        newer.id = "find-2".into();
        state.begin("tab", newer);
        assert_eq!(state.with("tab", "find-1", |found| found.total()), None);
        assert_eq!(state.with("tab", "find-2", |found| found.total()), Some(4));
        assert!(state.snapshot("tab", "find-1").is_none());
    }

    #[test]
    fn a_frame_with_matches_but_no_working_highlight_selects_the_rectangle_fallback() {
        let mut found = session(&[2, 0]);
        assert!(!found.fallback());
        found.frames[1].matches = 1;
        found.frames[1].highlighted = false;
        assert!(found.fallback());
        found.frames[1].matches = 0;
        assert!(!found.fallback());
    }

    #[test]
    fn the_global_cap_counts_every_frame_and_never_reports_more_than_the_limit() {
        let mut found = session(&[999, 1]);
        assert_eq!((found.total(), found.capped()), (1000, false));
        assert!(found.apply_report("frame-0", 1000, 0, false));
        assert_eq!(found.counted(), 1001);
        assert_eq!(
            found.summary(),
            Summary {
                matches: 1000,
                active: 0,
                capped: true
            }
        );
        assert!(found.apply_report("frame-0", 990, 0, false));
        assert_eq!((found.total(), found.capped()), (991, false));
        assert!(found.apply_report("frame-1", 20, 0, false));
        assert_eq!((found.total(), found.capped()), (1000, true));
    }

    #[test]
    fn matches_beyond_the_global_cap_are_neither_numbered_nor_reachable() {
        let mut found = session(&[1000, 5]);
        assert_eq!(found.locate(1000), Some((0, 999)));
        assert_eq!(found.locate(1001), None);
        found.active = Some((1, 2));
        assert_eq!(found.number(), 0, "the 1003rd match is beyond the cap");
        assert_eq!(found.step(true), 1);
        assert_eq!(found.step(false), 1000);
        found.active = Some((0, 999));
        assert_eq!(found.number(), 1000);
        assert_eq!(found.step(true), 1, "stepping wraps inside the cap");
        let mut small = session(&[2, 2]);
        small.frames[1].capped = true;
        assert!(
            small.capped(),
            "a frame that hit its own limit caps the session"
        );
    }

    #[test]
    fn a_capped_frame_marks_the_whole_session_capped() {
        let mut found = session(&[1000, 0]);
        assert!(!found.capped());
        found.frames[1].capped = true;
        assert!(found.capped());
        assert!(found.summary().capped);
    }

    #[test]
    fn reports_parse_the_script_payload_and_reject_wrong_types() {
        let call = |payload: serde_json::Value| BindingCall {
            tab_target_id: "tab".into(),
            execution_context_id: 1,
            payload,
        };
        let parsed = parse_report::<Report>(&call(json!({
            "name": "shell-find", "session": "s", "frame": "f", "matches": 3, "active": 1, "capped": true
        })))
        .unwrap();
        assert_eq!((parsed.matches, parsed.active, parsed.capped), (3, 1, true));
        assert!(parse_report::<Report>(&call(json!({
            "session": "s", "frame": "f", "matches": "3", "active": 1, "capped": true
        })))
        .is_none());
        assert!(parse_report::<Report>(&call(json!({
            "session": "s", "frame": "f", "matches": -1, "active": 1, "capped": true
        })))
        .is_none());
    }

    #[test]
    fn replies_serialize_to_the_contract_and_add_rects_only_for_the_fallback() {
        let reply = reply_of(None, 9, Vec::new());
        assert_eq!(
            serde_json::to_value(&reply).unwrap(),
            json!({"find_seq": 9, "matches": 0, "active": 0, "capped": false})
        );
        let mut found = session(&[3]);
        found.active = Some((0, 1));
        let rect = FindRect {
            x: 1.0,
            y: 2.0,
            width: 3.0,
            height: 4.0,
            active: true,
        };
        let with_rects = reply_of(Some(&found), 7, vec![rect]);
        let value = serde_json::to_value(&with_rects).unwrap();
        assert_eq!(value["matches"], 3);
        assert_eq!(value["active"], 2);
        assert_eq!(
            value["rects"],
            json!([{"x": 1.0, "y": 2.0, "width": 3.0, "height": 4.0, "active": true}])
        );
    }
}

#[cfg(test)]
mod live_tests {
    use std::time::Duration;

    use super::*;
    use crate::shell::events::Read;
    use crate::shell::page_scripts::live::{until, Live};

    fn find_with(
        live: &Live,
        query: &str,
        action: FindAction,
        (match_case, whole_word): (bool, bool),
        find_seq: u64,
    ) -> FindReply {
        run(
            live.ownership(),
            live.world(),
            &live.tab,
            &FindRequest {
                query: query.into(),
                match_case,
                whole_word,
                action,
                find_seq,
            },
        )
        .unwrap()
    }

    fn find(live: &Live, query: &str, action: FindAction, find_seq: u64) -> FindReply {
        find_with(live, query, action, (false, false), find_seq)
    }

    fn next_update(
        hub: &crate::shell::events::ShellEvents,
        cursor: &mut crate::shell::events::Cursor,
        tab_id: &str,
        wanted: impl Fn(usize) -> bool,
    ) -> Option<(u64, usize, usize, bool)> {
        loop {
            match hub.next(cursor) {
                Read::Event(envelope) => {
                    if let ShellEvent::FindUpdated {
                        tab_id: id,
                        find_seq,
                        matches,
                        active,
                        capped,
                    } = envelope.event.as_ref()
                    {
                        if id == tab_id && wanted(*matches) {
                            return Some((*find_seq, *matches, *active, *capped));
                        }
                    }
                }
                _ => return None,
            }
        }
    }

    fn no_update(
        hub: &crate::shell::events::ShellEvents,
        cursor: &mut crate::shell::events::Cursor,
        tab_id: &str,
    ) -> bool {
        std::thread::sleep(Duration::from_millis(900));
        next_update(hub, cursor, tab_id, |_| true).is_none()
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_find_counts_only_visible_text_across_light_shadow_and_frames() {
        let live = Live::start();
        live.open("/shell-find.html");
        let all = find(&live, "kiwi", FindAction::Find, 1);
        assert_eq!(
            (all.find_seq, all.matches, all.active, all.capped),
            (1, 10, 1, false)
        );
        assert!(all.rects.is_empty());
        let words = find_with(&live, "kiwi", FindAction::Find, (false, true), 2);
        assert_eq!(words.matches, 9);
        let cased = find_with(&live, "kiwi", FindAction::Find, (true, false), 3);
        assert_eq!(cased.matches, 7);
        for unseen in ["invisible", "hidden kiwi", "kiwi in script"] {
            assert_eq!(
                find(&live, unseen, FindAction::Find, 4).matches,
                0,
                "{unseen}"
            );
        }
        assert_eq!(find(&live, "kiwi across", FindAction::Find, 5).matches, 1);
        assert_eq!(find(&live, "across  an", FindAction::Find, 6).matches, 1);
        assert_eq!(find(&live, "a.b*(c)[d]", FindAction::Find, 7).matches, 0);
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_find_cycles_through_every_match_in_document_order_and_wraps() {
        let live = Live::start();
        live.open("/shell-find.html");
        let frames = live.frames();
        let active_in = |frame: &str| {
            live.utility(frame, "CSS.highlights.has('refact-find-active')")
                .as_bool()
                .unwrap()
        };
        let mut seen = vec![find(&live, "kiwi", FindAction::Find, 1).active];
        for seq in 2..=10 {
            let reply = find(&live, "kiwi", FindAction::Next, seq);
            assert_eq!((reply.matches, reply.find_seq), (10, seq));
            seen.push(reply.active);
        }
        assert_eq!(seen, (1..=10).collect::<Vec<_>>());
        assert_eq!(find(&live, "kiwi", FindAction::Next, 11).active, 1);
        assert_eq!(find(&live, "kiwi", FindAction::Prev, 12).active, 10);
        assert_eq!(find(&live, "kiwi", FindAction::Prev, 13).active, 9);
        assert_eq!(
            (active_in(&frames[0]), active_in(&frames[1])),
            (false, true)
        );
        assert_eq!(find(&live, "kiwi", FindAction::Prev, 14).active, 8);
        assert_eq!(
            (active_in(&frames[0]), active_in(&frames[1])),
            (true, false)
        );
        let scrolled = live.json(
            "(() => { const r = document.getElementById('far').getBoundingClientRect(); return { middle: r.top + r.height / 2, viewport: innerHeight / 2, scrollY }; })()",
        );
        assert!(scrolled["scrollY"].as_f64().unwrap() > 400.0, "{scrolled}");
        let off =
            (scrolled["middle"].as_f64().unwrap() - scrolled["viewport"].as_f64().unwrap()).abs();
        assert!(off < 40.0, "the active match must be centered: {scrolled}");
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_find_scrolls_a_match_inside_a_nested_scroller_into_view() {
        let live = Live::start();
        live.open("/shell-find.html");
        let reply = find(&live, "deep kiwi", FindAction::Find, 1);
        assert_eq!((reply.matches, reply.active), (1, 1));
        let view = live.json(
            "(() => { const d = document.getElementById('deep').getBoundingClientRect(); const s = document.getElementById('scroller').getBoundingClientRect(); return { middle: d.top + d.height / 2, top: s.top, bottom: s.bottom, height: innerHeight, scroller: document.getElementById('scroller').scrollTop }; })()",
        );
        let middle = view["middle"].as_f64().unwrap();
        assert!(view["scroller"].as_f64().unwrap() > 100.0, "{view}");
        assert!(
            middle > view["top"].as_f64().unwrap() && middle < view["bottom"].as_f64().unwrap(),
            "{view}"
        );
        assert!(
            middle > 0.0 && middle < view["height"].as_f64().unwrap(),
            "{view}"
        );
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_find_styles_every_frame_with_its_own_inspector_sheet_and_clear_removes_it_all() {
        let live = Live::start();
        live.open("/shell-find.html");
        let frames = live.frames();
        assert_eq!(frames.len(), 2);
        let color = "getComputedStyle(document.documentElement, '::highlight(refact-find)').backgroundColor";
        for frame in &frames {
            assert_eq!(live.utility(frame, color), "rgba(0, 0, 0, 0)");
        }
        find(&live, "kiwi", FindAction::Find, 1);
        for (frame, highlights) in frames.iter().zip([2, 1]) {
            assert_eq!(live.utility(frame, color), "rgb(255, 225, 77)", "{frame}");
            assert_eq!(
                live.utility(frame, "CSS.highlights.size").as_i64(),
                Some(highlights),
                "the first match lives in the main frame, so only it holds an active highlight"
            );
        }
        assert_eq!(live.eval("document.styleSheets.length").as_i64(), Some(1));
        assert_eq!(
            live.eval("document.querySelectorAll('style').length")
                .as_i64(),
            Some(1)
        );
        let cleared = find(&live, "", FindAction::Clear, 2);
        assert_eq!(
            (
                cleared.find_seq,
                cleared.matches,
                cleared.active,
                cleared.capped
            ),
            (2, 0, 0, false)
        );
        for frame in &frames {
            assert_eq!(
                live.utility(frame, "CSS.highlights.size").as_i64(),
                Some(0),
                "{frame}"
            );
        }
        let again = find(&live, "kiwi", FindAction::Next, 3);
        assert_eq!((again.matches, again.active), (10, 1));
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_find_publishes_live_counts_only_when_the_matches_change() {
        let live = Live::start();
        live.open("/shell-find.html");
        let hub = live.ownership().shell_events().unwrap();
        let tab_id = live.tab_id();
        let (mut cursor, _) = hub.begin(None);
        let before = find(&live, "kiwi", FindAction::Find, 5);
        assert_eq!(before.matches, 10);
        live.eval("window.addKiwi()");
        let added = until(|| next_update(hub, &mut cursor, &tab_id, |matches| matches == 11));
        assert_eq!(added, (5, 11, 1, false));
        live.eval("window.removeKiwi()");
        let removed = until(|| next_update(hub, &mut cursor, &tab_id, |matches| matches == 10));
        assert_eq!(removed, (5, 10, 1, false));
        live.eval("document.body.append(Object.assign(document.createElement('p'), { textContent: 'nothing to see' })); 0");
        assert!(
            no_update(hub, &mut cursor, &tab_id),
            "an unrelated mutation must not publish a count"
        );
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_find_is_dropped_by_navigation_and_a_frame_navigation_forces_a_rescan() {
        let live = Live::start();
        live.open("/shell-find.html");
        let hub = live.ownership().shell_events().unwrap();
        let tab_id = live.tab_id();
        assert_eq!(find(&live, "kiwi", FindAction::Find, 1).matches, 10);
        let (mut cursor, _) = hub.begin(None);
        live.eval("document.getElementById('frame').src = '/shell-clipboard-frame.html'; 0");
        let trimmed = until(|| next_update(hub, &mut cursor, &tab_id, |matches| matches == 8));
        assert_eq!((trimmed.0, trimmed.1), (1, 8));
        let rescanned = find(&live, "kiwi", FindAction::Next, 2);
        assert_eq!((rescanned.matches, rescanned.active), (8, 1));
        let (mut cursor, _) = hub.begin(None);
        live.open("/shell-clipboard.html");
        let dropped = until(|| next_update(hub, &mut cursor, &tab_id, |matches| matches == 0));
        assert_eq!((dropped.0, dropped.1, dropped.2), (2, 0, 0));
        let fresh = find(&live, "Copy this", FindAction::Next, 3);
        assert_eq!((fresh.matches, fresh.active), (1, 1));
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_find_drops_the_matches_of_a_removed_frame() {
        let live = Live::start();
        live.open("/shell-find.html");
        let hub = live.ownership().shell_events().unwrap();
        let tab_id = live.tab_id();
        assert_eq!(find(&live, "kiwi", FindAction::Find, 1).matches, 10);
        let (mut cursor, _) = hub.begin(None);
        live.eval("document.getElementById('frame').remove(); 0");
        let trimmed = until(|| next_update(hub, &mut cursor, &tab_id, |matches| matches == 8));
        assert_eq!((trimmed.0, trimmed.1, trimmed.2), (1, 8, 1));
        let cycled = find(&live, "kiwi", FindAction::Next, 2);
        assert_eq!((cycled.matches, cycled.active), (8, 1));
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_find_follows_the_flat_tree_through_slots_fallbacks_and_nested_shadow_roots() {
        let live = Live::start();
        live.open("/shell-find-slots.html");
        let frames = live.frames();
        let active_text = || {
            live.utility(
                &frames[0],
                "[...CSS.highlights.get('refact-find-active')][0].startContainer.parentElement.textContent",
            )
        };
        let first = find(&live, "needle", FindAction::Find, 1);
        assert_eq!((first.matches, first.active), (5, 1));
        let mut order = vec![active_text()];
        for seq in 2..=5 {
            assert_eq!(
                find(&live, "needle", FindAction::Next, seq).active,
                seq as usize
            );
            order.push(active_text());
        }
        assert_eq!(
            order,
            [
                "slotted needle",
                "named needle",
                "fallback needle B",
                "outer needle",
                "inner needle"
            ]
        );
        for (query, expected) in [
            ("fallback needle B", 1),
            ("fallback needle A", 0),
            ("orphan", 0),
            ("inner needle", 1),
        ] {
            assert_eq!(
                find(&live, query, FindAction::Find, 9).matches,
                expected,
                "{query}"
            );
        }
    }

    fn cap_pages(top: usize) -> Vec<(String, String)> {
        vec![
            (
                "/cap-top.html".into(),
                format!(
                    "<!doctype html><body><p id=p>{}</p><iframe src=\"/cap-child.html\"></iframe></body>",
                    "needle ".repeat(top)
                ),
            ),
            (
                "/cap-child.html".into(),
                "<!doctype html><body><p>needle</p></body>".into(),
            ),
        ]
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_find_never_publishes_more_than_the_global_cap_when_a_frame_grows() {
        let live = Live::start_with(None, cap_pages(999));
        live.open("/cap-top.html");
        let hub = live.ownership().shell_events().unwrap();
        let tab_id = live.tab_id();
        let before = find(&live, "needle", FindAction::Find, 1);
        assert_eq!((before.matches, before.capped), (1000, false));
        let (mut cursor, _) = hub.begin(None);
        live.eval("document.getElementById('p').firstChild.data += 'needle '; 0");
        let grown = until(|| next_update(hub, &mut cursor, &tab_id, |_| true));
        assert_eq!(
            (grown.1, grown.3),
            (1000, true),
            "1,001 matches exist but at most 1,000 are reported"
        );
        live.eval("document.getElementById('p').firstChild.data = 'needle '.repeat(5); 0");
        let shrunk = until(|| next_update(hub, &mut cursor, &tab_id, |_| true));
        assert_eq!((shrunk.1, shrunk.3), (6, false));
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_find_counts_a_frame_again_once_another_frame_gives_budget_back() {
        let live = Live::start_with(None, cap_pages(1000));
        live.open("/cap-top.html");
        let hub = live.ownership().shell_events().unwrap();
        let tab_id = live.tab_id();
        let before = find(&live, "needle", FindAction::Find, 1);
        assert_eq!(
            (before.matches, before.capped),
            (1000, true),
            "1,001 matches exist"
        );
        let (mut cursor, _) = hub.begin(None);
        live.eval("document.getElementById('p').firstChild.data = 'needle '.repeat(990); 0");
        let shrunk = until(|| next_update(hub, &mut cursor, &tab_id, |_| true));
        assert_eq!(
            (shrunk.1, shrunk.3),
            (991, false),
            "the child frame's match counts again once the top frame shrank"
        );
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_find_keeps_reporting_live_counts_after_a_cdp_reconnect() {
        let mut live = Live::start();
        live.open("/shell-find.html");
        assert_eq!(find(&live, "kiwi", FindAction::Find, 1).matches, 10);
        live.reconnect();
        let hub = live.ownership().shell_events().unwrap();
        let tab_id = live.tab_id();
        let again = find(&live, "kiwi", FindAction::Find, 2);
        assert_eq!((again.find_seq, again.matches, again.active), (2, 10, 1));
        let (mut cursor, _) = hub.begin(None);
        live.eval("window.addKiwi(); 0");
        let added = until(|| next_update(hub, &mut cursor, &tab_id, |matches| matches == 11));
        assert_eq!(added, (2, 11, 1, false));
        live.eval("window.removeKiwi(); 0");
        let removed = until(|| next_update(hub, &mut cursor, &tab_id, |matches| matches == 10));
        assert_eq!(removed, (2, 10, 1, false));
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_find_caps_at_one_thousand_matches() {
        let body = format!(
            "<!doctype html><body><p>{}</p><p>{}</p></body>",
            "alpha ".repeat(1000),
            "beta ".repeat(1001)
        );
        let live = Live::start_with(None, vec![("/big.html".into(), body)]);
        live.open("/big.html");
        let exact = find(&live, "alpha", FindAction::Find, 1);
        assert_eq!((exact.matches, exact.capped), (1000, false));
        let over = find(&live, "beta", FindAction::Find, 2);
        assert_eq!((over.matches, over.capped, over.active), (1000, true, 1));
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_find_returns_rectangles_when_highlights_are_unusable() {
        let live = Live::start();
        live.open("/shell-find.html");
        let frames = live.frames();
        live.utility(
            &frames[0],
            "globalThis.Highlight = undefined; typeof Highlight",
        );
        let reply = find(&live, "far kiwi", FindAction::Find, 1);
        assert_eq!((reply.matches, reply.active), (1, 1));
        assert_eq!(reply.rects.len(), 1, "{reply:?}");
        let rect = &reply.rects[0];
        let far = live.json(
            "(() => { const r = document.getElementById('far').getBoundingClientRect(); return { x: r.x, y: r.y, bottom: r.bottom, right: r.right }; })()",
        );
        assert!(rect.active);
        assert!(
            rect.x >= far["x"].as_f64().unwrap() - 1.0
                && rect.x + rect.width <= far["right"].as_f64().unwrap() + 1.0
        );
        assert!(
            rect.y >= far["y"].as_f64().unwrap() - 1.0
                && rect.y + rect.height <= far["bottom"].as_f64().unwrap() + 1.0
        );
        assert!(rect.width > 20.0 && rect.height > 8.0);
        let with_highlights = find(&live, "frame kiwi", FindAction::Find, 2);
        assert_eq!(with_highlights.matches, 2);
        assert!(
            with_highlights.rects.iter().all(|r| r.x > 300.0),
            "only the frame without highlights... {with_highlights:?}"
        );
    }
}
