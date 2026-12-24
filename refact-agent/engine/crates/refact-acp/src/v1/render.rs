//! Updates as v1 `session/update` notifications.
//!
//! Every value names what it changes, so nothing has to be remembered here. What the client did not
//! declare arrives in the plainest form it understands.

use agent_client_protocol::v1::schema::{
    AvailableCommand, AvailableCommandInput, AvailableCommandsUpdate, BlobResourceContents,
    CompactionStatus as WireCompactionStatus, CompactionUpdate, ConfigOptionUpdate, Content,
    ContentBlock, ContentChunk, Cost, CurrentModeUpdate, Diff, EmbeddedResource,
    EmbeddedResourceResource, Error, ErrorStopReason, IdleStateUpdate, IdleStopReason,
    ImageContent, Meta, Notice as WireNotice, NoticeSeverity, Plan, PlanEntry, PlanEntryPriority,
    PlanEntryStatus, PlanItems, PlanRemoved, PlanUpdate, PlanUpdateContent,
    RequiresActionStateUpdate, ResourceLink, RunningStateUpdate, SessionCancelCapabilities,
    SessionConfigBoolean, SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory,
    SessionConfigSelect, SessionConfigSelectGroup, SessionConfigSelectOption,
    SessionConfigSelectOptions, SessionInfo as WireRow, SessionInfoUpdate, SessionMode,
    SessionModeState, SessionUpdate, StateUpdate, SubagentSessionCapabilities, SubagentUpdate,
    Terminal, TextResourceContents, ToolCall, ToolCallContent, ToolCallLocation, ToolCallStatus,
    ToolCallUpdate, ToolCallUpdateFields, ToolKind as WireToolKind, UnstructuredCommandInput,
    UsageUpdate,
};
use serde_json::{json, Value};

use super::air;
use crate::core::SessionRow;
use crate::features::{ChildSessions, Features, TerminalOutput};
use crate::update::{
    Block, ChildAgent, ChildStatus, Choice, Command, Compaction, CompactionStatus, ConfigCategory,
    ConfigKind, ConfigOption, Failure, FailureState, Location, Notice, PlanItem, PlanStatus,
    ResourceBody, SessionInfo, Severity, TerminalEvent, TerminalUpdate, TextDelta, ToolContent,
    ToolKind, ToolStatus, ToolUpdate, Update,
};

const PLAN: &str = "tasks";

pub(super) fn update(update: Update, features: &Features) -> Vec<SessionUpdate> {
    let one = match update {
        // The client shows its own prompts already.
        Update::UserMessage(message) if message.own_prompt.is_some() => return Vec::new(),
        Update::UserMessage(message) => {
            let id = message.message_id;
            let blocks = message.blocks.into_iter();
            return blocks
                .map(|block| SessionUpdate::UserMessageChunk(chunk(&id, content(block))))
                .collect();
        }
        Update::Text(delta) => SessionUpdate::AgentMessageChunk(text_chunk(delta)),
        Update::Thought(delta) => SessionUpdate::AgentThoughtChunk(text_chunk(delta)),
        Update::Media {
            message_id,
            block,
        } => SessionUpdate::AgentMessageChunk(chunk(&message_id, content(block))),
        Update::Tool(tool) => tool_call(tool, features),
        Update::Terminal(terminal) => match terminal_event(terminal, features) {
            Some(update) => update,
            None => return Vec::new(),
        },
        Update::Plan(items) => {
            let entries = items.into_iter().map(plan_entry).collect();
            if features.plan_updates {
                let items = PlanItems::new(PLAN, entries);
                SessionUpdate::PlanUpdate(PlanUpdate::new(PlanUpdateContent::Items(items)))
            } else {
                SessionUpdate::Plan(Plan::new(entries))
            }
        }
        Update::GoalPlan {
            id,
            text,
        } if features.plan_updates => match text {
            Some(text) => {
                SessionUpdate::PlanUpdate(PlanUpdate::new(PlanUpdateContent::markdown(id, text)))
            }
            None => SessionUpdate::PlanRemoved(PlanRemoved::new(id)),
        },
        Update::Usage(usage) => {
            // The size is required, and a guess would be wrong.
            let Some(size) = usage.size else {
                return Vec::new();
            };
            let cost = usage.cost_usd.map(|amount| Cost::new(amount, "USD"));
            SessionUpdate::UsageUpdate(UsageUpdate::new(usage.used, size).cost(cost))
        }
        Update::Compaction(compaction) if features.compaction => compaction_update(compaction),
        Update::Compaction(compaction) => compaction_call(compaction, features),
        Update::Failure(failure) => match failure_update(failure, features) {
            Some(update) => update,
            None => return Vec::new(),
        },
        Update::Notice(notice) => notice_update(notice, features),
        Update::Child(child) if features.child_sessions == ChildSessions::Standard => {
            match child_update(child) {
                Some(update) => SessionUpdate::SubagentUpdate(update),
                None => return Vec::new(),
            }
        }
        Update::ChildDirectory {
            session,
            cwd,
        } if features.child_sessions == ChildSessions::Standard => {
            SessionUpdate::SubagentUpdate(SubagentUpdate::new(session.to_string()).cwd(cwd))
        }
        Update::Info(info) => match info_update(info, features) {
            Some(update) => SessionUpdate::SessionInfoUpdate(update),
            None => return Vec::new(),
        },
        Update::Config(options) => {
            let mode = modes(&options, features).map(|modes| {
                SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new(modes.current_mode_id))
            });
            let options = ConfigOptionUpdate::new(config_options(options, features));
            return std::iter::once(SessionUpdate::ConfigOptionUpdate(options))
                .chain(mode)
                .collect();
        }
        Update::Commands(commands) => {
            let commands = commands.into_iter().map(|row| command(row, features));
            SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(commands.collect()))
        }
        Update::ReplayComplete => match air::replay_end(features) {
            Some(update) => update,
            None => return Vec::new(),
        },
        // The call that writes the plan shows it.
        Update::GoalPlan {
            ..
        } => return Vec::new(),
        // v1 has no words for these.
        Update::Rewritten {
            ..
        }
        | Update::Removed {
            ..
        }
        | Update::Child(_)
        | Update::ChildDirectory {
            ..
        }
        | Update::Task(_) => return Vec::new(),
    };
    vec![one]
}

fn text_chunk(delta: TextDelta) -> ContentChunk {
    chunk(&delta.message_id, delta.text.into())
}

fn chunk(message_id: &str, content: ContentBlock) -> ContentChunk {
    ContentChunk::new(content).message_id(message_id)
}

pub(super) fn content(block: Block) -> ContentBlock {
    match block {
        Block::Text(text) => text.into(),
        Block::Image {
            mime_type,
            data,
        } => ContentBlock::Image(ImageContent::new(data, mime_type)),
        Block::Link(link) => ContentBlock::ResourceLink(
            ResourceLink::new(link.name, link.uri)
                .title(link.title)
                .description(link.description)
                .mime_type(link.mime_type),
        ),
        Block::Resource {
            uri,
            mime_type,
            body,
        } => ContentBlock::Resource(EmbeddedResource::new(match body {
            ResourceBody::Text(text) => EmbeddedResourceResource::TextResourceContents(
                TextResourceContents::new(text, uri).mime_type(mime_type),
            ),
            ResourceBody::Blob(blob) => EmbeddedResourceResource::BlobResourceContents(
                BlobResourceContents::new(blob, uri).mime_type(mime_type),
            ),
        })),
    }
}

// Tool calls.

fn meta(value: Value) -> Option<Meta> {
    match value {
        Value::Object(meta) => Some(meta),
        _ => None,
    }
}

fn both(one: Option<Meta>, other: Option<Meta>) -> Option<Meta> {
    match (one, other) {
        (Some(mut one), Some(other)) => {
            one.extend(other);
            Some(one)
        }
        (one, other) => one.or(other),
    }
}

fn tool_call(tool: ToolUpdate, features: &Features) -> SessionUpdate {
    if !tool.first {
        return SessionUpdate::ToolCallUpdate(tool_call_update(tool, features));
    }
    // Zed creates the display terminal from this first report only.
    let terminal = tool.content.iter().flatten().find_map(|part| match part {
        ToolContent::Terminal(id) => Some(json!({"terminal_info": {"terminal_id": id}})),
        _ => None,
    });
    let meta = both(terminal.and_then(meta), air::tool(&tool, features));
    let title = tool.title.or_else(|| tool.name.clone());
    let mut call = ToolCall::new(tool.id, title.unwrap_or_else(|| "Tool".into()))
        .name(tool.name)
        .content(tool_content(tool.content.unwrap_or_default(), features))
        .locations(locations(tool.locations.unwrap_or_default()))
        .raw_input(tool.raw_input)
        .raw_output(tool.raw_output)
        .meta(meta);
    if let Some(kind) = tool.kind {
        call = call.kind(tool_kind(kind));
    }
    if let Some(status) = tool.status {
        call = call.status(tool_status(status));
    }
    SessionUpdate::ToolCall(call)
}

pub(super) fn tool_call_update(tool: ToolUpdate, features: &Features) -> ToolCallUpdate {
    let meta = air::tool(&tool, features);
    let fields = ToolCallUpdateFields::new()
        .name(tool.name)
        .title(tool.title)
        .kind(tool.kind.map(tool_kind))
        .status(tool.status.map(tool_status))
        .content(tool.content.map(|parts| tool_content(parts, features)))
        .locations(tool.locations.map(locations))
        .raw_input(tool.raw_input)
        .raw_output(tool.raw_output);
    ToolCallUpdate::new(tool.id, fields).meta(meta)
}

fn tool_content(parts: Vec<ToolContent>, features: &Features) -> Vec<ToolCallContent> {
    parts
        .into_iter()
        .filter_map(|part| match part {
            ToolContent::Block(block) => {
                Some(ToolCallContent::Content(Content::new(content(block))))
            }
            ToolContent::Diff(diff) if diff.is_empty() => None,
            ToolContent::Diff(diff) => Some(ToolCallContent::Diff(
                air::patched(&diff, features)
                    .unwrap_or_else(|| Diff::new(diff.path, diff.new_text).old_text(diff.old_text)),
            )),
            ToolContent::Terminal(id) => (features.terminal_output != TerminalOutput::None)
                .then(|| ToolCallContent::Terminal(Terminal::new(id))),
        })
        .collect()
}

fn locations(locations: Vec<Location>) -> Vec<ToolCallLocation> {
    locations
        .into_iter()
        .map(|location| ToolCallLocation::new(location.path).line(location.line))
        .collect()
}

fn tool_kind(kind: ToolKind) -> WireToolKind {
    match kind {
        ToolKind::Read => WireToolKind::Read,
        ToolKind::Edit => WireToolKind::Edit,
        ToolKind::Delete => WireToolKind::Delete,
        ToolKind::Move => WireToolKind::Move,
        ToolKind::Search => WireToolKind::Search,
        ToolKind::Execute => WireToolKind::Execute,
        ToolKind::Think => WireToolKind::Think,
        ToolKind::Fetch => WireToolKind::Fetch,
        ToolKind::SwitchMode => WireToolKind::SwitchMode,
        ToolKind::Other => WireToolKind::Other,
    }
}

fn tool_status(status: ToolStatus) -> ToolCallStatus {
    match status {
        ToolStatus::Pending => ToolCallStatus::Pending,
        ToolStatus::InProgress => ToolCallStatus::InProgress,
        ToolStatus::Completed => ToolCallStatus::Completed,
        ToolStatus::Failed | ToolStatus::Cancelled => ToolCallStatus::Failed,
    }
}

fn terminal_event(terminal: TerminalUpdate, features: &Features) -> Option<SessionUpdate> {
    let id = terminal.terminal_id;
    let output = match features.terminal_output {
        TerminalOutput::Zed => "terminal_output",
        TerminalOutput::JetBrains => "terminal_output_delta",
        TerminalOutput::None => return None,
    };
    let value = match terminal.event {
        TerminalEvent::Started {
            cwd, ..
        } => json!({"terminal_info": {"terminal_id": id, "cwd": cwd?}}),
        TerminalEvent::Output(data) => json!({output: {"terminal_id": id, "data": data}}),
        TerminalEvent::Exited {
            code,
            signal,
        } => json!({
            "terminal_exit": {"terminal_id": id, "exit_code": code, "signal": signal}
        }),
    };
    let update = ToolCallUpdate::new(terminal.tool_id, ToolCallUpdateFields::new());
    Some(SessionUpdate::ToolCallUpdate(update.meta(meta(value))))
}

// Compaction, failures and notices.

fn compaction_update(compaction: Compaction) -> SessionUpdate {
    let status = match compaction.status {
        CompactionStatus::Running => WireCompactionStatus::InProgress,
        CompactionStatus::Completed => WireCompactionStatus::Completed,
        CompactionStatus::Failed => WireCompactionStatus::Failed,
    };
    let mut update = CompactionUpdate::new(compaction.id, status);
    if let Some(summary) = compaction.summary {
        update = update.summary(vec![ContentBlock::from(summary)]);
    }
    if let Some(error) = compaction.error {
        update = update.error(error);
    }
    SessionUpdate::CompactionUpdate(update)
}

/// A tool call shows how long it takes and whether it worked.
fn compaction_call(compaction: Compaction, features: &Features) -> SessionUpdate {
    let meta = air::compaction(&compaction, features);
    let status = match compaction.status {
        CompactionStatus::Running => ToolCallStatus::InProgress,
        CompactionStatus::Completed => ToolCallStatus::Completed,
        CompactionStatus::Failed => ToolCallStatus::Failed,
    };
    let text =
        compaction.error.or_else(
            || match (compaction.tokens_before, compaction.tokens_after) {
                (Some(before), Some(after)) => Some(format!("{before} → {after} tokens")),
                _ => None,
            },
        );
    let content = text.map(|text| ToolCallContent::Content(Content::new(ContentBlock::from(text))));
    SessionUpdate::ToolCall(
        ToolCall::new(compaction.id, "Compact the conversation")
            .kind(WireToolKind::Think)
            .status(status)
            .content(content.into_iter().collect())
            .meta(meta),
    )
}

fn failure_update(failure: Failure, features: &Features) -> Option<SessionUpdate> {
    if features.failures {
        return Some(air::failure(failure));
    }
    if features.notices {
        let severity = match failure.state {
            FailureState::Retrying => Severity::Warning,
            // The answer that follows says it.
            FailureState::Recovered => return None,
            FailureState::Final => Severity::Error,
        };
        return Some(wire_notice(severity, failure.title, failure.details));
    }
    let text = match failure.state {
        FailureState::Retrying if failure.revision == 1 => format!("_{}_", failure.title),
        FailureState::Retrying | FailureState::Recovered => return None,
        FailureState::Final => {
            let details = failure
                .details
                .filter(|details| *details != failure.title)
                .map(|details| format!("\n\n{details}"));
            format!("**{}**{}", failure.title, details.unwrap_or_default())
        }
    };
    Some(plain(&failure.id, &text))
}

fn notice_update(notice: Notice, features: &Features) -> SessionUpdate {
    let link = notice.link.as_ref();
    let link = link.map(|url| format!("[Open the chat in Refact]({url})"));
    if features.failures && notice.severity != Severity::Info {
        air::notice(notice)
    } else if features.notices {
        wire_notice(notice.severity, notice.text, link)
    } else {
        let link = link.map(|link| format!(" {link}")).unwrap_or_default();
        plain(&notice.id, &format!("_{}_{link}", notice.text))
    }
}

fn wire_notice(severity: Severity, title: String, description: Option<String>) -> SessionUpdate {
    let severity = match severity {
        Severity::Info => NoticeSeverity::Info,
        Severity::Warning => NoticeSeverity::Warning,
        Severity::Error => NoticeSeverity::Error,
    };
    SessionUpdate::Notice(WireNotice::new(severity, title).description(description))
}

/// Clients without message ids append this to the text before it.
fn plain(id: &str, text: &str) -> SessionUpdate {
    SessionUpdate::AgentMessageChunk(chunk(id, format!("\n\n{text}\n\n").into()))
}

// The session, plans, options and commands.

fn info_update(info: SessionInfo, features: &Features) -> Option<SessionInfoUpdate> {
    let meta = air::session_info(&info, features);
    if info.title.is_none() && info.updated_at.is_none() && meta.is_none() {
        return None;
    }
    let mut update = SessionInfoUpdate::new().meta(meta);
    if let Some(title) = info.title {
        update = update.title(title);
    }
    if let Some(updated_at) = info.updated_at {
        update = update.updated_at(updated_at);
    }
    Some(update)
}

pub(super) fn row(row: SessionRow, features: &Features) -> WireRow {
    let meta = air::row(&row, features);
    WireRow::new(row.id.to_string(), row.cwd)
        .title(row.title)
        .updated_at(row.updated_at)
        .meta(meta)
}

fn plan_entry(item: PlanItem) -> PlanEntry {
    let (status, text) = match item.status {
        PlanStatus::Pending => (PlanEntryStatus::Pending, item.text),
        PlanStatus::InProgress => (PlanEntryStatus::InProgress, item.text),
        PlanStatus::Completed => (PlanEntryStatus::Completed, item.text),
        PlanStatus::Failed => (PlanEntryStatus::Pending, format!("Failed: {}", item.text)),
    };
    PlanEntry::new(text, PlanEntryPriority::Medium, status)
}

pub(super) fn config_options(
    options: Vec<ConfigOption>,
    features: &Features,
) -> Vec<SessionConfigOption> {
    let effort = options.iter().find_map(|option| match &option.kind {
        ConfigKind::Select {
            recommended, ..
        } if option.category == ConfigCategory::ThoughtLevel => recommended.clone(),
        _ => None,
    });
    options
        .into_iter()
        .map(|option| config_option(option, effort.as_deref(), features))
        .collect()
}

/// `effort`: the one recommended for the model in use.
fn config_option(
    option: ConfigOption,
    effort: Option<&str>,
    features: &Features,
) -> SessionConfigOption {
    let mut meta = None;
    let kind = match option.kind {
        ConfigKind::Select {
            current,
            choices,
            recommended,
        } => {
            meta = air::recommended(recommended.as_deref(), features);
            let options = select_options(choices, |choice| {
                let effort = effort.filter(|_| choice.value == current);
                air::efforts(&choice.efforts, effort, features)
                    .or_else(|| air::mode(choice.mode, features))
            });
            SessionConfigKind::Select(SessionConfigSelect::new(current, options))
        }
        ConfigKind::Toggle(current) => {
            SessionConfigKind::Boolean(SessionConfigBoolean::new(current))
        }
    };
    let category = match option.category {
        ConfigCategory::Mode => Some(SessionConfigOptionCategory::Mode),
        ConfigCategory::Model => Some(SessionConfigOptionCategory::Model),
        ConfigCategory::ThoughtLevel => Some(SessionConfigOptionCategory::ThoughtLevel),
        ConfigCategory::Other => None,
    };
    SessionConfigOption::new(option.id, option.name, kind)
        .description(option.description)
        .category(category)
        .meta(meta)
}

fn select_options(
    choices: Vec<Choice>,
    meta: impl Fn(&Choice) -> Option<Meta>,
) -> SessionConfigSelectOptions {
    let grouped = choices.iter().any(|choice| choice.group.is_some());
    let mut groups: Vec<SessionConfigSelectGroup> = Vec::new();
    let mut plain = Vec::new();
    for choice in choices {
        let meta = meta(&choice);
        let option = SessionConfigSelectOption::new(choice.value, choice.name)
            .description(choice.description)
            .meta(meta);
        if !grouped {
            plain.push(option);
            continue;
        }
        let name = choice.group.unwrap_or_else(|| "Other".into());
        match groups.iter_mut().find(|group| group.name == name) {
            Some(group) => group.options.push(option),
            None => groups.push(SessionConfigSelectGroup::new(
                name.clone(),
                name,
                vec![option],
            )),
        }
    }
    if grouped {
        SessionConfigSelectOptions::Grouped(groups)
    } else {
        SessionConfigSelectOptions::Ungrouped(plain)
    }
}

/// The mode option once more, for clients that know session modes but not options.
pub(super) fn modes(options: &[ConfigOption], features: &Features) -> Option<SessionModeState> {
    options.iter().find_map(|option| match &option.kind {
        ConfigKind::Select {
            current,
            choices,
            ..
        } if option.category == ConfigCategory::Mode => Some(SessionModeState::new(
            current.clone(),
            choices
                .iter()
                .map(|choice| {
                    SessionMode::new(choice.value.clone(), choice.name.clone())
                        .description(choice.description.clone())
                        .meta(air::mode(choice.mode, features))
                })
                .collect(),
        )),
        _ => None,
    })
}

fn command(command: Command, features: &Features) -> AvailableCommand {
    let meta = air::command(command.skill.as_ref(), features);
    let input = command
        .hint
        .map(|hint| AvailableCommandInput::Unstructured(UnstructuredCommandInput::new(hint)));
    AvailableCommand::new(command.name, command.description)
        .input(input)
        .meta(meta)
}

// Child agents.

fn child_update(child: ChildAgent) -> Option<SubagentUpdate> {
    let session = child.session?;
    let state = match child.status {
        ChildStatus::Queued => None,
        ChildStatus::Running => Some(StateUpdate::Running(RunningStateUpdate::new())),
        ChildStatus::WaitingForApproval => {
            Some(StateUpdate::RequiresAction(RequiresActionStateUpdate::new()))
        }
        ChildStatus::Completed => Some(idle(IdleStopReason::EndTurn)),
        ChildStatus::Cancelled => Some(idle(IdleStopReason::Cancelled)),
        ChildStatus::Failed => {
            let mut error = Error::internal_error();
            if let Some(message) = child.error {
                error.message = message;
            }
            Some(idle(IdleStopReason::Error(
                ErrorStopReason::new().error(error),
            )))
        }
    };
    let capabilities = if child.status.is_final() {
        SubagentSessionCapabilities::new()
    } else {
        SubagentSessionCapabilities::new().cancel(SessionCancelCapabilities::new())
    };
    let update = SubagentUpdate::new(session.to_string())
        .title(child.title)
        .capabilities(capabilities);
    Some(match state {
        Some(state) => update.state(state),
        None => update,
    })
}

fn idle(reason: IdleStopReason) -> StateUpdate {
    StateUpdate::Idle(IdleStateUpdate::new().stop_reason(reason))
}
