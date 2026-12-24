//! One open session: a task that owns the chat's state and everything that happens to it, in order.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use futures::stream::{FuturesUnordered, StreamExt};
use futures::FutureExt;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::asks::{Ask, OwnContent};
use super::briefing::Briefing;
use super::children::Child;
use super::commands::LentSkills;
use super::compact::Compact;
use super::goals::PendingGoal;
use super::loans::{Loans, SAY_AFTER};
use super::memory::Memory;
use super::outcome::{failed, LOST};
use super::output::Pauses;
use super::paths::{is_same, Paths, Renaming};
use super::sources::Sources;
use super::tasks::LoneTurn;
use super::turns::{Failing, Prompt};
use super::{
    Children, CoreError, GoalChange, Opened, PromptEvent, PromptEvents, PromptTicket, Reply,
    Steered, CLOSE_TIMEOUT,
};
use crate::backend::{
    BackendError, Closed, EngineCall, EngineReply, Frame, OpenedChat, Topic, Workspace,
};
use crate::chat::{Change, Chat, Seen};
use crate::client::{Client, FormReply, PermissionReply};
use crate::components::catalog::{Catalog, SettingError};
use crate::components::editor::EditorLink;
use crate::components::mcp::{McpLease, McpServer, McpStatus};
use crate::components::seen::SeenStore;
use crate::components::sessions::{SessionRow, Sessions};
use crate::engine::Engine;
use crate::ids::SessionId;
use crate::update::{
    Block, ChangedFiles, ConfigKind, ConfigOption, ConfigValue, FailureState, Notice, SessionInfo,
    Severity, ToolStatus, ToolUpdate, TurnEnd, Update,
};

/// How long to wait for the chat's first snapshot, and for a new one after changes were lost.
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a confirmed setting may take to show up in the chat.
const SETTING_TIMEOUT: Duration = Duration::from_secs(5);
const REOPEN_DELAYS: [Duration; 3] = [
    Duration::ZERO,
    Duration::from_secs(1),
    Duration::from_secs(3),
];
/// Snapshots that must not fail in a row before the stream counts as broken.
const MAX_LOSSES: u32 = 4;

/// What an opening client gets of the conversation.
pub(super) enum History {
    /// All of it, before the response.
    Whole,
    /// What it missed, after the response. Only for a session that is not open yet.
    Since(Box<Seen>),
    Nothing,
}

impl History {
    fn is_whole(&self) -> bool {
        matches!(self, Self::Whole)
    }

    fn seen(&self) -> Option<&Seen> {
        match self {
            Self::Since(seen) => Some(seen),
            Self::Whole | Self::Nothing => None,
        }
    }
}

pub(super) enum Command {
    Open {
        history: History,
        servers: Vec<McpServer>,
        servers_wait: Duration,
        skill_roots: Option<Vec<PathBuf>>,
        reply: Reply<Result<Opened, CoreError>>,
    },
    /// The client does not wait for the opening any more.
    GiveUp,
    Prompt {
        ticket: PromptTicket,
        blocks: Vec<Block>,
        skill_roots: Option<Vec<PathBuf>>,
        events: PromptEvents,
    },
    Steer {
        ticket: PromptTicket,
        blocks: Vec<Block>,
        may_start: bool,
        reply: oneshot::Sender<Result<Steered, CoreError>>,
    },
    CancelPrompt(PromptTicket),
    Cancel,
    CancelChild(SessionId),
    ChangeGoal {
        ticket: PromptTicket,
        change: GoalChange,
        reply: oneshot::Sender<Result<(), CoreError>>,
    },
    StopTask {
        task: String,
        reply: oneshot::Sender<Result<bool, CoreError>>,
    },
    SetOption(Setting),
    Options(oneshot::Sender<Vec<ConfigOption>>),
    /// Is answered in its turn.
    Fence(oneshot::Sender<()>),
    Row(Box<SessionRow>),
    Close(Ending),
}

impl Command {
    fn is_cancel(&self) -> bool {
        matches!(
            self,
            Self::Cancel | Self::CancelPrompt(_) | Self::CancelChild(_)
        )
    }

    /// Answers it without carrying it out. A reply that is dropped says that it was cancelled.
    fn refuse(self) {
        if let Self::Prompt {
            mut events, ..
        } = self
        {
            events(PromptEvent::Ended {
                end: TurnEnd::Cancelled,
                failure: None,
                files: ChangedFiles::default(),
            });
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ending {
    /// The client closed the session.
    Closed,
    /// The client is gone. A chat that pursues a goal goes on.
    Disconnected,
}

#[derive(Clone)]
pub(super) struct Handle {
    commands: mpsc::UnboundedSender<Command>,
    tickets: Arc<AtomicU64>,
    closing: Arc<AtomicBool>,
    over: CancellationToken,
}

impl Handle {
    /// A command for a session that ended meanwhile is dropped, and with it its reply.
    pub(super) fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    pub(super) fn close(&self, ending: Ending) {
        self.closing.store(true, Ordering::Relaxed);
        self.send(Command::Close(ending));
    }

    pub(super) fn is_closing(&self) -> bool {
        self.closing.load(Ordering::Relaxed) || self.commands.is_closed()
    }

    /// Waits until nothing of a closing session is left. An engine that does not answer delays that
    /// by [`CLOSE_TIMEOUT`] for what has to stop, and again for what was lent.
    pub(super) async fn over(&self) {
        self.over.cancelled().await;
    }

    pub(super) fn next_ticket(&self) -> u64 {
        self.tickets.fetch_add(1, Ordering::Relaxed)
    }
}

/// A finished piece of work that must not block the session.
pub(super) enum Event {
    History {
        call: EngineCall,
        result: Result<EngineReply, BackendError>,
    },
    /// For one subscription of the chat's stream.
    SnapshotDeadline(u32),
    /// For one interruption of the chat's stream.
    StaleDeadline(u64),
    /// Without a lease the former one was confirmed.
    Lent {
        serial: u64,
        result: Result<(Option<McpLease>, Vec<McpStatus>), BackendError>,
    },
    SkillsLent {
        serial: u64,
        result: Result<Option<McpLease>, BackendError>,
    },
    SkillsFound {
        serial: u64,
        result: Result<Vec<crate::update::Command>, BackendError>,
    },
    /// The client does not want to wait any longer for its servers in this opening.
    ServersDeadline(u64),
    LoansLate(u64),
    LoansMissed(u64),
    Reopened {
        /// Refact was started for it if need be.
        on_purpose: bool,
        result: Result<OpenedChat, BackendError>,
    },
    /// For one interruption of the chat's stream.
    StartLate(u64),
    Sent {
        id: String,
        result: Result<EngineReply, BackendError>,
    },
    /// The chat's stream did not show an unconfirmed message for a while.
    SearchDeadline(PromptTicket),
    Stopped {
        prompts: Vec<(String, Result<EngineReply, BackendError>)>,
        aborted: Option<Result<EngineReply, BackendError>>,
    },
    /// The engine reported this end, and its stream had time to do so too.
    EndDeadline {
        ticket: PromptTicket,
        end: TurnEnd,
    },
    Compact {
        ticket: PromptTicket,
        result: Result<EngineReply, BackendError>,
    },
    Permission {
        ask: u64,
        reply: PermissionReply,
        own: Option<OwnContent>,
    },
    Form {
        ask: u64,
        reply: FormReply,
    },
    PrintQuestions(u64),
    AskOnceMore(u64),
    EditsAllowed {
        ask: u64,
        result: Result<EngineReply, BackendError>,
    },
    Decided {
        asks: Vec<u64>,
        result: Result<EngineReply, BackendError>,
    },
    DecisionDeadline(Vec<u64>),
    OptionSet(Result<(), SettingError>),
    SettingDeadline(u64),
    GoalSent {
        request: String,
        result: Result<EngineReply, BackendError>,
    },
    GoalDeadline(String),
    NoteDue,
    /// Since the output of a command was shown.
    PauseOver(Source),
    ChildCancelled(Result<EngineReply, BackendError>),
    ChildDone(SessionId),
    CloseDeadline,
    /// Work nobody waits for.
    Done,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum Source {
    Chat,
    Process(String),
    Child(SessionId),
    ChildProcess(SessionId, String),
}

/// The chat's own stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Link {
    /// Frames arrive, or will again without help.
    Up,
    /// Waiting for the first snapshot of a new subscription.
    Starting,
    /// Waiting for the engine to load the chat again.
    Reopening,
    Down {
        code: &'static str,
        message: String,
    },
}

pub(super) struct Opening {
    serial: u64,
    history: History,
    reply: Reply<Result<Opened, CoreError>>,
    fetching: bool,
    /// The history changed while it was read: this request is out of date.
    outdated: Option<EngineCall>,
    /// The rest of the history cannot be read.
    gave_up: bool,
    pub(super) waits_for_servers: bool,
    pub(super) notices: Vec<String>,
}

/// A setting that the client changes.
pub(super) struct Setting {
    /// Prompts with a later one were written for it.
    pub(super) ticket: u64,
    pub(super) option: String,
    pub(super) value: ConfigValue,
    pub(super) reply: oneshot::Sender<Result<Vec<ConfigOption>, CoreError>>,
    pub(super) sent: bool,
    /// It waits once more if it turns out that Refact did not run.
    pub(super) again: bool,
    /// Refact made the change, and the chat is about to show it.
    pub(super) confirmed: bool,
}

#[derive(Default)]
struct Closing {
    expired: bool,
}

pub(super) struct Session {
    pub(super) id: SessionId,
    pub(super) engine: Engine,
    pub(super) client: Arc<dyn Client>,
    pub(super) paths: Option<Paths>,
    pub(super) workspace: Workspace,
    pub(super) chat: Chat,
    pub(super) catalog: Arc<Catalog>,
    catalog_changes: Option<watch::Receiver<u64>>,
    /// Where a new chat has to work. Checked once, before anything runs in it.
    expected_root: Option<PathBuf>,

    pub(super) sources: Sources<Source>,
    backlog: VecDeque<(Source, Frame)>,
    pub(super) pauses: Pauses,
    pub(super) jobs: FuturesUnordered<BoxFuture<'static, Event>>,
    pub(super) link: Link,
    /// Counts the subscriptions of the chat's stream.
    pub(super) epoch: u32,
    losses: u32,
    /// The interruption since which the stream has sent no snapshot.
    stale: Option<u64>,

    pub(super) opening: Option<Opening>,
    /// The client got the response to its opening, and nothing else so far.
    pub(super) briefing: Option<Briefing>,
    opened: bool,
    /// Whether the client hears about changes. Off while its picture of the chat is rebuilt.
    pub(super) live: bool,
    /// What it has to hear if that fails, because it goes on with the picture that it has.
    pub(super) untold: Vec<Update>,
    pub(super) deferred: Vec<Command>,
    closing: Option<Closing>,

    pub(super) prompts: Vec<Prompt>,
    pub(super) compact: Option<Compact>,
    /// Cancelled prompts whose message the engine may still receive.
    pub(super) forsaken: HashSet<String>,
    /// The prompt whose turn waits for an answer in text.
    pub(super) suspended: Option<String>,
    pub(super) failing: Failing,
    pub(super) stops: usize,
    /// Those of the whole chat, which would also take what comes after them.
    pub(super) aborts: usize,
    pub(super) lone_turn: LoneTurn,
    pub(super) goals: Vec<PendingGoal>,
    pub(super) asks: Vec<Ask>,
    /// If no message waits for it, such an answer counts as one in the chat.
    pub(super) form_answers: HashSet<String>,
    /// The question in text after which nobody said anything.
    pub(super) last_question: Option<u64>,
    /// When a prompt ended last.
    pub(super) last_end: Option<tokio::time::Instant>,
    pub(super) serial: u64,
    /// What the client knows about unfinished calls.
    pub(super) tools: HashMap<String, ToolUpdate>,

    settings_changed: bool,
    options: Vec<ConfigOption>,
    /// Changed one after the other: what can be chosen depends on the choices before.
    settings: VecDeque<Setting>,
    title: Option<String>,
    archived: bool,

    pub(super) announced: Children,
    pub(super) children: HashMap<SessionId, Child>,
    pub(super) loans: Loans,
    pub(super) lent_skills: LentSkills,
    editor: Option<EditorLink>,
    rows: Arc<Sessions>,
    pub(super) memory: Memory,
    /// What a returning client knows of child agents that were at work.
    pub(super) recalled: HashMap<String, Seen>,
    /// This connection created the chat, and nobody wrote to it as far as is known here.
    pub(super) unused: bool,
}

pub(super) struct Start {
    pub(super) id: SessionId,
    pub(super) engine: Engine,
    pub(super) client: Arc<dyn Client>,
    /// The directory as the client named it.
    pub(super) cwd: PathBuf,
    pub(super) workspace: Workspace,
    pub(super) catalog: Arc<Catalog>,
    pub(super) children: Children,
    pub(super) rows: Arc<Sessions>,
    pub(super) seen: Option<Arc<SeenStore>>,
    /// For a chat that was just created: where it has to work.
    pub(super) expected_root: Option<PathBuf>,
    /// See [`Session::unused`].
    pub(super) unused: bool,
}

pub(super) fn after(delay: Duration, event: Event) -> BoxFuture<'static, Event> {
    async move {
        tokio::time::sleep(delay).await;
        event
    }
    .boxed()
}

pub(super) fn request_id() -> String {
    Uuid::new_v4().to_string()
}

impl Session {
    pub(super) fn start(start: Start) -> Handle {
        let (sender, commands) = mpsc::unbounded_channel();
        let features = Arc::new(start.client.features().clone());
        let paths = Paths::new(&start.cwd, &start.workspace.cwd);
        let client = match paths.clone() {
            Some(paths) => Arc::new(Renaming {
                client: start.client,
                paths,
            }),
            None => start.client,
        };
        let mut session = Self {
            chat: Chat::new(start.id.clone(), &start.workspace, features),
            catalog_changes: Some(start.catalog.watch()),
            id: start.id,
            engine: start.engine,
            client,
            paths,
            workspace: start.workspace,
            catalog: start.catalog,
            unused: start.unused,
            expected_root: start.expected_root,
            sources: Sources::new(),
            backlog: VecDeque::new(),
            pauses: Pauses::default(),
            jobs: FuturesUnordered::new(),
            link: Link::Starting,
            epoch: 0,
            losses: 0,
            stale: None,
            opening: None,
            briefing: None,
            opened: false,
            live: false,
            untold: Vec::new(),
            deferred: Vec::new(),
            closing: None,
            prompts: Vec::new(),
            compact: None,
            forsaken: HashSet::new(),
            suspended: None,
            failing: Failing::default(),
            stops: 0,
            aborts: 0,
            lone_turn: LoneTurn::default(),
            goals: Vec::new(),
            asks: Vec::new(),
            form_answers: HashSet::new(),
            last_question: None,
            last_end: None,
            serial: 0,
            tools: HashMap::new(),
            settings_changed: true,
            options: Vec::new(),
            settings: VecDeque::new(),
            title: None,
            archived: false,
            announced: start.children,
            children: HashMap::new(),
            loans: Loans::default(),
            lent_skills: LentSkills::default(),
            editor: None,
            rows: start.rows,
            memory: Memory::new(start.seen),
            recalled: HashMap::new(),
        };
        session.follow_chat();
        let over = CancellationToken::new();
        let ends = over.clone().drop_guard();
        tokio::spawn(async move {
            session.run(commands).await;
            drop(ends);
        });
        Handle {
            commands: sender,
            tickets: Arc::default(),
            closing: Arc::default(),
            over,
        }
    }

    async fn run(mut self, mut commands: mpsc::UnboundedReceiver<Command>) {
        // Nobody can send commands any more. The channel would say so again and again.
        let mut deserted = false;
        while !self.is_over() {
            if let Some(briefing) = self.briefing.take_if(|_| self.opening.is_none()) {
                self.brief(briefing, &mut commands).await;
                self.settle();
                continue;
            }
            if let Some((source, frame)) = self.backlog.pop_front() {
                self.on_frame(source, frame);
                self.settle();
                continue;
            }
            // Commands first: a flood of frames must not delay a cancel.
            tokio::select! {
                biased;
                command = commands.recv(), if !deserted => match command {
                    Some(command) => self.on_command(command),
                    None => {
                        deserted = true;
                        self.close(Ending::Disconnected);
                    }
                },
                event = self.jobs.select_next_some(), if !self.jobs.is_empty() => {
                    self.on_event(event);
                }
                changed = catalog_changed(&mut self.catalog_changes) => {
                    self.on_catalog(changed);
                }
                (source, frame) = self.sources.next() => self.on_frame(source, frame),
            }
            self.settle();
        }
        self.clean_up().await;
    }

    async fn clean_up(mut self) {
        self.withdraw_asks();
        drop(self.editor.take());
        self.announced.forget(&self.id);
        // Everything that could still speak for this session ends before the leases do.
        self.jobs.clear();
        self.last_note().await;
        self.release_loans().await;
        if self.unused {
            delete_unused(&self.rows, &self.id).await;
        }
    }

    pub(super) fn next_serial(&mut self) -> u64 {
        self.serial += 1;
        self.serial
    }

    pub(super) fn chat_path(&self, rest: &str) -> String {
        format!("/chats/{}{rest}", self.id.chat_id())
    }

    /// Sends one command to the chat.
    pub(super) fn command(
        &self,
        body: Value,
        then: impl FnOnce(Result<EngineReply, BackendError>) -> Event + Send + 'static,
    ) {
        self.call(EngineCall::post(self.chat_path("/commands"), body), then);
    }

    pub(super) fn call(
        &self,
        call: EngineCall,
        then: impl FnOnce(Result<EngineReply, BackendError>) -> Event + Send + 'static,
    ) {
        let engine = self.engine.clone();
        self.jobs
            .push(async move { then(engine.call(call).await) }.boxed());
    }

    pub(super) fn tell(&mut self, update: Update) {
        if !self.live {
            if self.opened {
                self.untold.push(update);
            }
            return;
        }
        if let Some(update) = self.hold_failure(update) {
            self.pass_on(update);
        }
    }

    pub(super) fn pass_on(&mut self, update: Update) {
        self.memory.stale = true;
        match &update {
            Update::Tool(tool) => self.remember_tool(tool),
            Update::Child(agent) => {
                let (parent, agent) = (self.id.clone(), agent.clone());
                self.tell_agent(&parent, agent);
                return;
            }
            // The client showed it when it was sent, perhaps before the question.
            Update::UserMessage(message) if message.own_prompt.is_some() => {}
            Update::Text(_) | Update::UserMessage(_) => self.last_question = None,
            Update::Failure(failure) if failure.state == FailureState::Final => {
                self.last_question = None;
            }
            _ => {}
        }
        self.client.update(&self.id, update);
    }

    pub(super) fn notice(&mut self, severity: Severity, text: impl Into<String>) {
        self.tell(Update::Notice(Notice {
            id: request_id(),
            severity,
            text: text.into(),
            link: None,
        }));
    }

    pub(super) fn tell_incomplete(&mut self) {
        self.tell(self.incomplete(&self.id));
    }

    /// What a client is told in this session, before the rest.
    pub(super) fn incomplete(&self, session: &SessionId) -> Update {
        Update::Notice(Notice {
            id: request_id(),
            severity: Severity::Info,
            text: "Some of what happened in this chat cannot be shown here".into(),
            link: self.chat_url(session),
        })
    }

    fn chat_url(&self, session: &SessionId) -> Option<String> {
        let project = self.engine.project_id();
        self.engine.backend().chat_url(project, session.chat_id())
    }

    fn remember_tool(&mut self, tool: &ToolUpdate) {
        if matches!(
            tool.status,
            Some(ToolStatus::Completed | ToolStatus::Failed | ToolStatus::Cancelled)
        ) {
            self.tools.remove(&tool.id);
            return;
        }
        let known = self
            .tools
            .entry(tool.id.clone())
            .or_insert_with(|| ToolUpdate {
                id: tool.id.clone(),
                ..ToolUpdate::default()
            });
        let patch = tool.clone();
        known.first |= patch.first;
        known.name = patch.name.or(known.name.take());
        known.title = patch.title.or(known.title.take());
        known.kind = patch.kind.or(known.kind);
        known.status = patch.status.or(known.status);
        known.content = patch.content.or(known.content.take());
        known.locations = patch.locations.or(known.locations.take());
        known.raw_input = patch.raw_input.or(known.raw_input.take());
        known.raw_output = patch.raw_output.or(known.raw_output.take());
        known.facts = patch.facts.or(known.facts.take());
    }

    pub(super) fn on_command(&mut self, command: Command) {
        match command {
            Command::Open {
                history,
                servers,
                servers_wait,
                skill_roots,
                reply,
            } => self.open(history, servers, servers_wait, skill_roots, reply),
            Command::Close(ending) => self.close(ending),
            Command::GiveUp => self.fail_opening(CoreError::Cancelled),
            command if self.closing.is_some() => command.refuse(),
            Command::Cancel if self.opening.is_some() && !self.opened => {
                // Without a prompt here it is meant for what the chat does.
                if !self.cancel_deferred(None) {
                    self.deferred.push(Command::Cancel);
                }
            }
            command if self.opening.is_some() && !(self.opened && command.is_cancel()) => {
                self.deferred.push(command);
            }
            Command::Prompt {
                ticket,
                blocks,
                skill_roots,
                events,
            } => {
                if let Some(roots) = skill_roots {
                    self.lend_skills(roots);
                }
                self.prompt(ticket, blocks, events, true);
            }
            Command::Steer {
                ticket,
                blocks,
                may_start,
                reply,
            } => self.steer(ticket, blocks, may_start, reply),
            Command::ChangeGoal {
                ticket,
                change,
                reply,
            } => self.change_goal(ticket, change, reply),
            Command::StopTask {
                task,
                reply,
            } => self.stop_task(&task, reply),
            Command::CancelPrompt(ticket) => self.cancel_prompt(ticket),
            Command::Cancel => self.cancel(),
            Command::CancelChild(child) => self.cancel_child(&child),
            Command::SetOption(setting) => {
                self.settings.push_back(setting);
                self.wake();
            }
            Command::Options(reply) => {
                let _ = reply.send(self.options.clone());
            }
            Command::Fence(reply) => {
                let _ = reply.send(());
            }
            Command::Row(row) => self.on_row(*row),
        }
    }

    /// Ends the prompts that wait for an opening, or the one that is meant. They never run. Returns
    /// whether there was one.
    pub(super) fn cancel_deferred(&mut self, only: Option<PromptTicket>) -> bool {
        let mut found = false;
        for command in std::mem::take(&mut self.deferred) {
            let is_meant = match &command {
                Command::Prompt {
                    ticket, ..
                }
                | Command::Steer {
                    ticket, ..
                } => {
                    let is_meant = only.is_none_or(|only| only == *ticket);
                    found |= is_meant;
                    is_meant
                }
                Command::ChangeGoal {
                    change, ..
                } => only.is_none() && change.starts_work(),
                _ => false,
            };
            match is_meant {
                true => command.refuse(),
                false => self.deferred.push(command),
            }
        }
        found
    }

    fn on_event(&mut self, event: Event) {
        match event {
            Event::History {
                call,
                result,
            } => self.on_history(call, result),
            Event::SnapshotDeadline(epoch) => {
                if self.link == Link::Starting && self.epoch == epoch {
                    self.down("disconnected", "Refact did not send the chat");
                }
            }
            Event::StaleDeadline(serial) => {
                // Nothing wakes the engine of a daemon that restarted, and a daemon that is gone
                // never says so. Opening the chat does the one and finds out about the other.
                if self.stale == Some(serial) && self.link == Link::Up {
                    self.reopen();
                }
            }
            Event::Lent {
                serial,
                result,
            } => self.on_lent(serial, result),
            Event::SkillsLent {
                serial,
                result,
            } => self.on_skills_lent(serial, result),
            Event::SkillsFound {
                serial,
                result,
            } => self.on_skills_found(serial, result),
            Event::ServersDeadline(serial) => {
                let opening = self.opening.as_mut();
                if let Some(opening) = opening.filter(|opening| opening.serial == serial) {
                    opening.waits_for_servers = false;
                }
            }
            Event::LoansLate(serial) => self.on_loans_late(serial),
            Event::LoansMissed(serial) => self.on_loans_missed(serial),
            Event::Reopened {
                on_purpose,
                result,
            } => self.on_reopened(on_purpose, result),
            Event::StartLate(serial) => {
                let waits = self.link == Link::Reopening && self.holds_words();
                if self.stale == Some(serial) && waits {
                    self.notice(Severity::Info, "Waiting for Refact to start");
                }
            }
            Event::Sent {
                id,
                result,
            } => self.on_sent(&id, result),
            Event::SearchDeadline(ticket) => self.on_search_deadline(ticket),
            Event::Stopped {
                prompts,
                aborted,
            } => self.on_stopped(prompts, aborted),
            Event::EndDeadline {
                ticket,
                end,
            } => self.end_prompt(ticket, end),
            Event::Compact {
                ticket,
                result,
            } => self.on_compact(ticket, result),
            Event::Permission {
                ask,
                reply,
                own,
            } => {
                self.on_permission(ask, reply);
                if let Some(own) = own {
                    self.show_own(own);
                }
            }
            Event::Form {
                ask,
                reply,
            } => self.on_form(ask, reply),
            Event::PrintQuestions(ask) => self.print_questions(ask),
            Event::AskOnceMore(ask) => self.ask_once_more(ask),
            Event::EditsAllowed {
                ask,
                result,
            } => self.on_edits_allowed(ask, result),
            Event::Decided {
                asks,
                result,
            } => self.on_decided(&asks, result),
            Event::DecisionDeadline(asks) => self.on_decision_deadline(&asks),
            Event::OptionSet(result) => self.on_option_set(result),
            Event::SettingDeadline(ticket) => {
                let first = self.settings.front();
                if first.is_some_and(|setting| setting.ticket == ticket) {
                    self.finish_setting(Ok(()));
                }
            }
            Event::GoalSent {
                request,
                result,
            } => self.on_goal_sent(request, result),
            Event::GoalDeadline(request) => self.on_goal_deadline(&request),
            Event::NoteDue => self.on_note_due(),
            Event::PauseOver(source) => self.on_pause_over(&source),
            Event::ChildCancelled(result) => self.on_child_cancelled(result),
            Event::ChildDone(child) => self.on_child_done(&child),
            Event::CloseDeadline => {
                if let Some(closing) = &mut self.closing {
                    closing.expired = true;
                }
            }
            Event::Done => {}
        }
    }

    /// Everything that follows from the state after something happened. Safe to repeat.
    fn settle(&mut self) {
        self.advance_opening();
        if self.opening.is_some() || self.briefing.is_some() || !self.opened {
            return;
        }
        if self.settings_changed {
            self.settings_changed = false;
            self.sync_options();
        }
        let was_stopping = self.is_stopping();
        self.reconcile_asks();
        self.settle_prompts();
        if was_stopping && !self.is_stopping() {
            // Child agents go on after Stop, and need what they asked for.
            self.reconcile_asks();
        }
        self.settle_compact();
        self.settle_goals();
        self.settle_turn();
        self.settle_memory();
        self.limit_output();
        self.send_setting();
    }

    // The chat's stream.

    fn follow_chat(&mut self) {
        self.epoch += 1;
        self.link = Link::Starting;
        let topic = Topic::chat("chat.thread", self.id.chat_id());
        self.sources
            .follow(Source::Chat, self.engine.subscribe(topic));
        self.jobs
            .push(after(SNAPSHOT_TIMEOUT, Event::SnapshotDeadline(self.epoch)));
    }

    fn on_frame(&mut self, source: Source, frame: Frame) {
        match source {
            Source::Chat => self.on_chat_frame(frame),
            Source::Child(id) => self.on_child_frame(&id, frame),
            source @ (Source::Process(_) | Source::ChildProcess(..)) => {
                self.on_output(source, frame);
            }
        }
    }

    fn on_chat_frame(&mut self, frame: Frame) {
        let is_snapshot = matches!(frame, Frame::Snapshot(_));
        if matches!(frame, Frame::Stale(_)) && self.stale.is_none() {
            let serial = self.next_serial();
            self.stale = Some(serial);
            self.pause_waiting();
            self.jobs
                .push(after(SNAPSHOT_TIMEOUT, Event::StaleDeadline(serial)));
        }
        let closed = match &frame {
            Frame::Closed(closed) => Some(closed.clone()),
            _ => None,
        };
        match self.chat.apply(frame) {
            Ok(applied) => {
                if applied.incomplete {
                    self.tell_incomplete();
                }
                for update in applied.updates {
                    self.tell(update);
                }
                for change in applied.changes {
                    self.on_change(change);
                }
            }
            Err(lost) => {
                tracing::warn!("{lost}");
                self.losses += 1;
                if self.losses > MAX_LOSSES {
                    self.down(
                        "disconnected",
                        "Refact's description of the chat makes no sense",
                    );
                } else {
                    self.follow_chat();
                }
                return;
            }
        }
        if let Some(opening) = &mut self.opening {
            opening.outdated = None;
        }
        if is_snapshot {
            self.link = Link::Up;
            self.losses = 0;
            if self.stale.take().is_some() {
                self.confirm_loans();
            }
            self.settings_changed = true;
            self.find_prompts();
            self.send_held_prompts();
        }
        match closed {
            Some(Closed::NotFound) => self.reopen(),
            Some(Closed::Ended(message)) => {
                self.sources.drop_source(&Source::Chat);
                self.down("disconnected", message);
            }
            None => {}
        }
    }

    fn on_change(&mut self, change: Change) {
        match change {
            Change::Settings => self.settings_changed = true,
            Change::Process {
                process_id, ..
            } => {
                let source = Source::Process(process_id);
                self.follow_process(source);
            }
            Change::Ack {
                request_id,
                accepted: false,
                result,
            } => {
                let error = result["error"].as_str().unwrap_or("Refact refused it");
                self.on_refused(&request_id, error);
                self.fail_goal(&request_id, error);
            }
            // `settle` looks at the state itself.
            Change::Run
            | Change::Pause
            | Change::ScriptApprovals
            | Change::Questions
            | Change::Goal
            | Change::Agents
            | Change::Submission(_)
            | Change::Ack {
                ..
            } => {}
        }
    }

    pub(super) fn follow_process(&mut self, source: Source) {
        let (chat, id) = match &source {
            Source::Process(id) => (&self.id, id),
            Source::ChildProcess(chat, id) => (chat, id),
            _ => return,
        };
        if !self.sources.follows(&source) {
            let topic = Topic {
                chat_id: Some(chat.chat_id().to_owned()),
                ..Topic::resource("exec.process", id).variant("transcript")
            };
            self.sources.follow(source, self.engine.subscribe(topic));
        }
    }

    /// Command output that is here already belongs before the end of its turn.
    pub(super) fn drain_output(&mut self) {
        while let Some((source, frame)) = self.sources.ready() {
            match source {
                Source::Process(_) => self.on_output(source, frame),
                source => self.backlog.push_back((source, frame)),
            }
        }
        self.tell_held_output();
    }

    /// Whether something that the user wrote or chose waits here.
    fn holds_words(&self) -> bool {
        self.holds_work()
            || self.holds_compact()
            || self.holds_goals()
            || self.settings.iter().any(|setting| !setting.sent)
    }

    /// The user wants something of the chat.
    pub(super) fn wake(&mut self) {
        self.loans.looked = false;
        if matches!(self.link, Link::Down { .. }) {
            self.reopen();
        }
    }

    /// Whether the user waits for the chat.
    fn is_wanted(&self) -> bool {
        self.opening.is_some() || self.holds_words()
    }

    /// Whether the chat's stream has to come back, after which everything that is missing is asked
    /// for again.
    pub(super) fn is_interrupted(&self) -> bool {
        self.stale.is_some()
    }

    /// A request found out that Refact does not run.
    pub(super) fn look_for_refact(&mut self) {
        let is_idle = matches!(self.link, Link::Up | Link::Down { .. });
        if is_idle && self.is_wanted() {
            self.reopen();
        }
    }

    /// The engine restarted, or unloaded the chat, or Refact does not run. It is started only if the
    /// user waits for the chat. Otherwise nobody could stop it while a session is open.
    pub(super) fn reopen(&mut self) {
        self.sources.drop_source(&Source::Chat);
        self.losses += 1;
        if self.losses > MAX_LOSSES {
            self.down("disconnected", "Refact keeps closing this chat");
            return;
        }
        self.link = Link::Reopening;
        self.pause_waiting();
        let stale = match self.stale {
            Some(serial) => serial,
            None => self.next_serial(),
        };
        self.stale = Some(stale);
        let on_purpose = self.is_wanted();
        if on_purpose {
            self.jobs.push(after(SAY_AFTER, Event::StartLate(stale)));
        }
        let engine = self.engine.clone();
        let chat = self.id.chat_id().to_owned();
        self.jobs.push(
            async move {
                Event::Reopened {
                    on_purpose,
                    result: load(&engine, &chat, on_purpose).await,
                }
            }
            .boxed(),
        );
    }

    fn on_reopened(&mut self, on_purpose: bool, result: Result<OpenedChat, BackendError>) {
        match result {
            Ok(_) => self.follow_chat(),
            // The user came while it was looked for.
            Err(error) if !on_purpose && self.is_wanted() && may_pass(&error) => self.reopen(),
            Err(error @ BackendError::ChatNotFound(_)) => {
                self.down("chat_not_found", error.to_string());
            }
            Err(error) => self.down("disconnected", error.to_string()),
        }
    }

    /// Nothing more is known about the chat, until the next prompt tries again.
    pub(super) fn down(&mut self, code: &'static str, message: impl Into<String>) {
        let message = message.into();
        self.link = Link::Down {
            code,
            // More is said after it.
            message: message.trim_end_matches('.').to_owned(),
        };
        self.losses = 0;
        if code == "chat_not_found" {
            // Nobody can take an answer any more.
            self.withdraw_asks();
        }
        self.fail_opening(CoreError::Failed(message.clone()));
        self.fail_prompts();
        self.fail_held_goals(&message);
        self.fail_unsent_settings(&message);
    }

    // Opening.

    fn open(
        &mut self,
        history: History,
        servers: Vec<McpServer>,
        servers_wait: Duration,
        skill_roots: Option<Vec<PathBuf>>,
        reply: Reply<Result<Opened, CoreError>>,
    ) {
        if self.closing.is_some() {
            reply(Err(CoreError::Cancelled));
            return;
        }
        // Resuming an open session leaves the client's picture as it is.
        self.live &= !history.is_whole();
        self.lend(servers, skill_roots);
        let serial = self.next_serial();
        let waits_for_servers = self.loans.a_server_starts();
        if waits_for_servers {
            self.jobs
                .push(after(servers_wait, Event::ServersDeadline(serial)));
        }
        self.opening = Some(Opening {
            serial,
            history,
            reply,
            fetching: false,
            outdated: None,
            gave_up: false,
            waits_for_servers,
            notices: Vec::new(),
        });
        let is_down = matches!(self.link, Link::Down { .. });
        if is_down || (self.link == Link::Up && self.is_interrupted()) {
            self.reopen();
        }
    }

    /// Whether this prompt would reach the chat with everything it may need. Settings that were
    /// chosen after it are not for it.
    pub(super) fn is_ready_for(&self, prompt: PromptTicket) -> bool {
        self.is_set_for(prompt) && !self.may_lack_loans() && self.has_all_loans()
    }

    /// The same without what the client lends.
    pub(super) fn is_set_for(&self, prompt: PromptTicket) -> bool {
        let settings = self.settings.iter();
        let mut chosen = settings.take_while(|setting| setting.ticket < prompt.0);
        self.link == Link::Up && self.aborts == 0 && chosen.all(|setting| setting.confirmed)
    }

    fn on_history(&mut self, call: EngineCall, result: Result<EngineReply, BackendError>) {
        let Some(opening) = &mut self.opening else {
            return;
        };
        opening.fetching = false;
        let error = match result {
            Ok(reply) if reply.is_success() => {
                let seen = opening.history.seen();
                match self.chat.add_history(seen, &call, reply.body) {
                    Ok(()) => return,
                    Err(lost) => lost.to_string(),
                }
            }
            Ok(reply) if reply.status == 409 => {
                opening.outdated = Some(call);
                return;
            }
            Ok(reply) => reply.error_text(),
            Err(error) => error.to_string(),
        };
        if opening.history.seen().is_some() {
            // The client goes on with what it has, and hears that something is missing.
            tracing::warn!("what the editor missed cannot be read: {error}");
            opening.gave_up = true;
            return;
        }
        self.fail_opening(CoreError::Failed(format!(
            "Refact could not read the chat's history: {error}"
        )));
    }

    fn advance_opening(&mut self) {
        let Some(opening) = &mut self.opening else {
            return;
        };
        if self.link != Link::Up || !self.chat.view().current {
            return;
        }
        if let Some(expected) = self.expected_root.take() {
            let root = self.chat.view().root.clone();
            if !root.as_deref().is_some_and(|root| is_same(root, &expected)) {
                let actual = root.map_or_else(
                    || "an unknown directory".to_owned(),
                    |root| root.display().to_string(),
                );
                self.fail_opening(CoreError::Failed(format!(
                    "The new chat would work in {actual} instead of {}",
                    expected.display()
                )));
                return;
            }
        }
        let reads = !matches!(opening.history, History::Nothing) && !opening.gave_up;
        if reads && !opening.fetching {
            if let Some(call) = self.chat.missing_history(opening.history.seen()) {
                if opening.outdated.as_ref() != Some(&call) {
                    opening.fetching = true;
                    self.call(call.clone(), move |result| Event::History {
                        call,
                        result,
                    });
                }
                return;
            }
        }
        if opening.fetching || opening.waits_for_servers {
            return;
        }
        if let Some(opening) = self.opening.take() {
            self.finish_opening(opening);
        }
    }

    fn finish_opening(&mut self, opening: Opening) {
        let was_live = std::mem::replace(&mut self.live, true);
        self.opened = true;
        if !was_live {
            self.tools.clear();
            self.untold.clear();
            if matches!(opening.history, History::Nothing) {
                self.chat.skip_history();
            }
        }
        let mut notices = opening.notices;
        if let Some(root) = &self.chat.view().root {
            // A worktree may lie inside the project.
            let places = [self.workspace.root(), &self.workspace.cwd];
            if !places.into_iter().any(|place| is_same(root, place)) {
                notices.push(format!("This chat works in {}", root.display()));
            }
        }
        if opening.history.is_whole() {
            for update in self.chat.replay() {
                self.tell(update);
            }
            // The client begins with an empty conversation, and only here they are known.
            self.forget_prints();
            // After the response nothing may look like history.
            for notice in std::mem::take(&mut notices) {
                self.notice(Severity::Warning, notice);
            }
        }
        self.options = self
            .catalog
            .options(self.chat.view(), self.client.features());
        (opening.reply)(Ok(Opened {
            id: self.id.clone(),
            project_id: self.engine.project_id().to_owned(),
            options: self.options.clone(),
            url: self.chat_url(&self.id),
        }));
        self.briefing = Some(Briefing {
            history: opening.history,
            incomplete: opening.gave_up,
            notices,
        });
    }

    fn fail_opening(&mut self, error: CoreError) {
        let Some(opening) = self.opening.take() else {
            return;
        };
        (opening.reply)(Err(error));
        if self.opened {
            self.live = true;
            if let Some(briefing) = self.briefing.take() {
                self.tell_briefing(briefing);
            }
            for update in std::mem::take(&mut self.untold) {
                self.tell(update);
            }
            for notice in opening.notices {
                self.notice(Severity::Warning, notice);
            }
        } else {
            self.close(Ending::Closed);
        }
        for command in std::mem::take(&mut self.deferred) {
            self.on_command(command);
        }
    }

    pub(super) fn link_editor(&mut self) {
        let features = self.client.features();
        if self.editor.is_none() && (features.read_files || features.write_files) {
            self.editor = Some(EditorLink::open(
                self.engine.clone(),
                self.id.clone(),
                self.client.clone(),
                vec![self.workspace.cwd.clone()],
            ));
        }
    }

    // Closing.

    pub(super) fn close(&mut self, ending: Ending) {
        if ending == Ending::Disconnected {
            self.client_left();
        }
        if self.closing.is_some() {
            return;
        }
        self.closing = Some(Closing::default());
        // Whoever leaves before hearing it has still missed it.
        self.briefing = None;
        self.fail_opening(CoreError::Cancelled);
        self.take_back_goals();
        if ending == Ending::Disconnected && self.pursues_goal() {
            self.prompts.clear();
            self.compact = None;
        } else if self.opened {
            self.stop_own_prompts();
        }
        self.jobs.push(after(CLOSE_TIMEOUT, Event::CloseDeadline));
    }

    fn is_over(&mut self) -> bool {
        match &self.closing {
            None => false,
            Some(closing) if closing.expired => {
                self.fail_unstopped_prompts();
                true
            }
            Some(_) => self.prompts.is_empty() && self.compact.is_none() && self.stops == 0,
        }
    }

    pub(super) fn is_closing(&self) -> bool {
        self.closing.is_some()
    }

    // Settings.

    /// Whether a setting is on its way to the chat.
    pub(super) fn changes_setting(&self) -> bool {
        let first = self.settings.front();
        first.is_some_and(|setting| setting.sent && !setting.confirmed)
    }

    /// Changes the next setting once the chat is there, unless something still waits that was written
    /// before it was chosen.
    fn send_setting(&mut self) {
        let next = self.settings.front().filter(|setting| !setting.sent);
        if self.link != Link::Up || next.is_none_or(|setting| self.waits_before(setting.ticket)) {
            return;
        }
        let Some(setting) = self.settings.front_mut() else {
            return;
        };
        setting.sent = true;
        let (option, value) = (setting.option.clone(), setting.value.clone());
        let (catalog, view) = (self.catalog.clone(), self.chat.view().clone());
        let chat = self.id.chat_id().to_owned();
        self.jobs.push(
            async move { Event::OptionSet(catalog.set(&chat, &view, &option, &value).await) }
                .boxed(),
        );
    }

    fn on_option_set(&mut self, result: Result<(), SettingError>) {
        if let Err(error) = result {
            let is_unsent = matches!(error, SettingError::Backend(BackendError::NotSent(_)));
            if !(is_unsent && self.hold_setting_again()) {
                self.finish_setting(Err(error.into()));
            }
            return;
        }
        if let Some(setting) = self.settings.front_mut() {
            setting.confirmed = true;
            let deadline = Event::SettingDeadline(setting.ticket);
            self.jobs.push(after(SETTING_TIMEOUT, deadline));
            self.settings_changed = true;
            self.send_held_prompts();
        }
    }

    /// Refact did not run, so the setting waits until it was started, like a prompt.
    fn hold_setting_again(&mut self) -> bool {
        let first = self.settings.front_mut();
        let Some(setting) = first.filter(|setting| setting.again) else {
            return false;
        };
        setting.again = false;
        setting.sent = false;
        self.look_for_refact();
        true
    }

    /// Refact cannot be reached. What is on its way tells by itself.
    fn fail_unsent_settings(&mut self, error: &str) {
        let settings = std::mem::take(&mut self.settings).into_iter();
        let (sent, unsent): (VecDeque<_>, VecDeque<_>) = settings.partition(|setting| setting.sent);
        self.settings = sent;
        for setting in unsent {
            self.fail_prompts_for(setting.ticket, error);
            let error = CoreError::Failed(error.to_owned());
            let _ = setting.reply.send(Err(error));
        }
    }

    fn finish_setting(&mut self, result: Result<(), CoreError>) {
        let Some(setting) = self.settings.pop_front() else {
            return;
        };
        if let Err(error) = &result {
            self.fail_prompts_for(setting.ticket, &error.to_string());
        }
        let _ = setting.reply.send(result.map(|()| self.options.clone()));
        self.send_held_prompts();
    }

    fn sync_options(&mut self) {
        let options = self
            .catalog
            .options(self.chat.view(), self.client.features());
        if options != self.options {
            self.options.clone_from(&options);
            self.tell(Update::Config(options));
        }
        self.sync_context_window();
        let shown = self.settings.front().is_some_and(|setting| {
            setting.confirmed && has_value(&self.options, &setting.option, &setting.value)
        });
        if shown {
            self.finish_setting(Ok(()));
        }
    }

    pub(super) fn sync_context_window(&mut self) {
        let tokens = self.catalog.context_window(self.chat.view().model());
        for update in self.chat.set_context_window(tokens) {
            self.tell(update);
        }
    }

    fn on_catalog(&mut self, changed: bool) {
        if !changed {
            self.catalog_changes = None;
            return;
        }
        self.settings_changed = true;
        self.tell_commands();
    }

    fn on_row(&mut self, row: SessionRow) {
        if row.title.is_some() && row.title != self.title {
            self.title.clone_from(&row.title);
            self.tell(Update::Info(SessionInfo {
                title: row.title,
                updated_at: Some(row.updated_at),
                ..SessionInfo::default()
            }));
        }
        if row.archived != self.archived {
            self.archived = row.archived;
            self.tell(Update::Info(SessionInfo {
                archived: Some(row.archived),
                ..SessionInfo::default()
            }));
        }
    }

    /// The engine lost track of a prompt it had accepted.
    pub(super) fn lost(cancelled: bool) -> TurnEnd {
        if cancelled {
            TurnEnd::Cancelled
        } else {
            failed("lost", LOST)
        }
    }
}

/// Loads the chat into the engine, and starts Refact before that if it may.
async fn load(engine: &Engine, chat: &str, starts: bool) -> Result<OpenedChat, BackendError> {
    if starts {
        engine.backend().start().await?;
    }
    let mut result = Err(BackendError::ChatNotFound(chat.to_owned()));
    for delay in REOPEN_DELAYS {
        tokio::time::sleep(delay).await;
        result = engine.backend().open_chat(engine.project_id(), chat).await;
        if !result.as_ref().is_err_and(may_pass) {
            break;
        }
    }
    result
}

/// Whether it may work a moment later.
fn may_pass(error: &BackendError) -> bool {
    matches!(
        error,
        BackendError::Unavailable(_) | BackendError::NotSent(_) | BackendError::OutcomeUnknown(_)
    )
}

/// The editor opened a session that nobody used. The engine keeps the chat if somebody did.
pub(super) async fn delete_unused(rows: &Sessions, id: &SessionId) {
    match tokio::time::timeout(CLOSE_TIMEOUT, rows.delete_if_empty(id)).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => tracing::warn!("an unused chat was not deleted: {error}"),
        Err(_) => tracing::warn!("an unused chat was not deleted in time"),
    }
}

async fn catalog_changed(changes: &mut Option<watch::Receiver<u64>>) -> bool {
    match changes {
        Some(changes) => changes.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}

/// Whether nothing more follows from this process.
pub(super) fn has_ended(frame: &Frame) -> bool {
    match frame {
        Frame::Closed(_) => true,
        Frame::Snapshot(state) | Frame::Delta(state) => state["process"]["status"]
            .as_str()
            .is_some_and(|status| !matches!(status, "starting" | "running")),
        Frame::Stale(_) => false,
    }
}

fn has_value(options: &[ConfigOption], id: &str, value: &ConfigValue) -> bool {
    options
        .iter()
        .find(|option| option.id == id)
        .is_some_and(|option| match (&option.kind, value) {
            (
                ConfigKind::Select {
                    current, ..
                },
                ConfigValue::Choice(value),
            ) => current == value,
            (ConfigKind::Toggle(current), ConfigValue::Toggle(value)) => current == value,
            _ => false,
        })
}
