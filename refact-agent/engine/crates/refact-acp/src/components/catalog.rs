//! Models, modes and commands, and changing a chat's settings.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, RwLock, RwLockReadGuard};

use futures::stream::{select_all, StreamExt};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use tokio::sync::watch;
use tokio_util::task::AbortOnDropHandle;
use uuid::Uuid;

use super::{closed, connection_ended, read_topic, SNAPSHOT_WAIT};
use crate::backend::{BackendError, EngineCall, EngineReply, Frame, Topic};
use crate::chat::ChatView;
use crate::engine::Engine;
use crate::features::Features;
use crate::update::{
    Choice, Command, ConfigCategory, ConfigKind, ConfigOption, ConfigValue, ModeKind, Skill,
};

const MODE: &str = "mode";
const MODEL: &str = "model";
const THOUGHT_LEVEL: &str = "thought_level";
const APPROVALS: &str = "approvals";

const DEFAULT_EFFORT: &str = "default";
/// For models that think but have no efforts to choose from.
const THINKING_ON: &str = "on";
const THINKING_OFF: &str = "off";
/// Only ever a current value: a token budget set in Refact's own UI.
const THINKING_BUDGET: &str = "budget";

const ASK: &str = "ask";
const EDITS: &str = "edits";
const ALL: &str = "all";

const CAPS_TOPIC: &str = "catalog.caps";
const MODES_TOPIC: &str = "catalog.modes";
const COMMANDS_TOPIC: &str = "catalog.commands";
/// The command that the agent itself carries out.
pub(crate) const COMPACT: &str = "compact";

/// What the user types for the skills that the client lends.
const LENT: &str = "/ide:";

/// What the project offers, kept current from `catalog.caps`, `catalog.modes` and
/// `catalog.commands`.
pub struct Catalog {
    engine: Engine,
    offers: Arc<RwLock<Offers>>,
    version: watch::Receiver<u64>,
    _follow: AbortOnDropHandle<()>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SettingError {
    #[error("{0}")]
    Invalid(String),
    /// The engine refused the change, which did not happen.
    #[error("{0}")]
    Refused(String),
    #[error(transparent)]
    Backend(#[from] BackendError),
}

/// Parts are absent until the engine has worked them out.
#[derive(Default)]
struct Offers {
    caps: Option<Caps>,
    modes: Option<Modes>,
    commands: Option<Commands>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
struct Caps {
    chat_models: BTreeMap<String, Model>,
    chat_default_model: String,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
struct Model {
    name: String,
    display_name: Option<String>,
    n_ctx: u64,
    enabled: bool,
    reasoning_effort_options: Option<Vec<String>>,
    supports_thinking_budget: bool,
    supports_adaptive_thinking_budget: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
struct Modes {
    modes: Vec<Mode>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
struct Mode {
    id: String,
    title: String,
    description: String,
    thread_defaults: Map<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
struct Commands {
    commands: Vec<CommandRow>,
    skills: Vec<CommandRow>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
struct CommandRow {
    name: String,
    description: String,
    argument_hint: Option<String>,
    user_invocable: bool,
    path: Option<PathBuf>,
}

/// What can follow the first characters of a message.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Completions {
    completions: Vec<String>,
    completion_details: HashMap<String, CommandRow>,
}

impl Model {
    fn title(&self, id: &str) -> String {
        self.display_name
            .as_deref()
            .into_iter()
            .chain([self.name.as_str(), id])
            .find(|name| !name.is_empty())
            .unwrap_or_default()
            .to_owned()
    }

    fn efforts(&self) -> &[String] {
        self.reasoning_effort_options.as_deref().unwrap_or_default()
    }

    fn has_budget(&self) -> bool {
        self.supports_thinking_budget || self.supports_adaptive_thinking_budget
    }
}

/// A section of a client-state topic: `sections.<name>` in a snapshot, `section` and `value` in a
/// change. `null` means that the engine is still working it out.
fn section<T: for<'de> Deserialize<'de>>(name: &str, payload: &Value) -> Option<T> {
    let value = if payload["section"] == name {
        &payload["value"]
    } else {
        &payload["sections"][name]
    };
    parse(name, value)
}

fn parse<T: for<'de> Deserialize<'de>>(what: &str, value: &Value) -> Option<T> {
    if value.is_null() {
        return None;
    }
    T::deserialize(value)
        .inspect_err(|error| tracing::warn!(what, %error, "unreadable catalog"))
        .ok()
}

impl Offers {
    /// Whether anything changed.
    fn apply(&mut self, topic: &str, payload: &Value) -> bool {
        fn put<T: PartialEq>(slot: &mut Option<T>, new: Option<T>) -> bool {
            let changed = new.is_some() && *slot != new;
            if changed {
                *slot = new;
            }
            changed
        }
        match topic {
            CAPS_TOPIC => put(&mut self.caps, section("caps", payload)),
            MODES_TOPIC => put(&mut self.modes, section("modes", payload)),
            _ => put(&mut self.commands, parse("commands", payload)),
        }
    }

    fn complete(&self) -> bool {
        self.caps.is_some() && self.modes.is_some() && self.commands.is_some()
    }

    fn model(&self, id: &str) -> Option<&Model> {
        self.caps.as_ref()?.chat_models.get(id)
    }
}

fn read(offers: &RwLock<Offers>) -> RwLockReadGuard<'_, Offers> {
    offers.read().unwrap_or_else(|error| error.into_inner())
}

impl Catalog {
    /// Returns once the first snapshots are in.
    pub async fn connect(engine: Engine) -> Result<Arc<Self>, BackendError> {
        let mut frames = select_all([CAPS_TOPIC, MODES_TOPIC, COMMANDS_TOPIC].map(|topic| {
            engine
                .subscribe(Topic::project(topic))
                .map(move |frame| (topic, frame))
                .boxed()
        }));
        let mut offers = Offers::default();
        let first = async {
            while !offers.complete() {
                match frames.next().await {
                    Some((topic, Frame::Snapshot(payload) | Frame::Delta(payload))) => {
                        offers.apply(topic, &payload);
                    }
                    Some((_, Frame::Stale(_))) => {}
                    Some((_, Frame::Closed(reason))) => return Err(closed(reason)),
                    None => return Err(connection_ended()),
                }
            }
            Ok(())
        };
        tokio::time::timeout(SNAPSHOT_WAIT, first)
            .await
            .unwrap_or_else(|_| {
                Err(BackendError::Unavailable(
                    "Refact is still loading its models and modes. Try again in a moment.".into(),
                ))
            })?;

        let offers = Arc::new(RwLock::new(offers));
        let (changed, version) = watch::channel(0);
        let shared = offers.clone();
        let follow = tokio::spawn(async move {
            while let Some((topic, frame)) = frames.next().await {
                match frame {
                    Frame::Snapshot(payload) | Frame::Delta(payload) => {
                        let mut offers = shared.write().unwrap_or_else(|error| error.into_inner());
                        if offers.apply(topic, &payload) {
                            drop(offers);
                            changed.send_modify(|version| *version += 1);
                        }
                    }
                    Frame::Stale(_) => {}
                    Frame::Closed(reason) => {
                        tracing::warn!(topic, ?reason, "the catalog is no longer updated");
                    }
                }
            }
        });
        Ok(Arc::new(Self {
            engine,
            offers,
            version,
            _follow: AbortOnDropHandle::new(follow),
        }))
    }

    /// Changes whenever models, modes or commands did.
    pub fn watch(&self) -> watch::Receiver<u64> {
        self.version.clone()
    }

    pub fn has_usable_model(&self) -> bool {
        let offers = read(&self.offers);
        offers
            .caps
            .as_ref()
            .is_some_and(|caps| caps.chat_models.values().any(|model| model.enabled))
    }

    pub fn context_window(&self, model: &str) -> Option<u64> {
        read(&self.offers)
            .model(model)
            .map(|model| model.n_ctx)
            .filter(|tokens| *tokens > 0)
    }

    /// Every option the client may show for the chat, whole.
    pub fn options(&self, view: &ChatView, _features: &Features) -> Vec<ConfigOption> {
        read(&self.offers).options(&view.thread)
    }

    /// A command or skill of the user with that name wins.
    pub fn offers_compact(&self) -> bool {
        let own = self.own_commands();
        own.is_some_and(|own| own.iter().all(|command| command.name != COMPACT))
    }

    pub fn commands(&self) -> Vec<Command> {
        let mut commands = self.own_commands().unwrap_or_default();
        if self.offers_compact() {
            commands.push(Command {
                name: COMPACT.into(),
                description: "Summarize the conversation to free up context".into(),
                hint: None,
                skill: None,
            });
        }
        commands
    }

    /// `None` until they are known.
    fn own_commands(&self) -> Option<Vec<Command>> {
        let offers = read(&self.offers);
        let catalog = offers.commands.as_ref()?;
        let commands = catalog.commands.iter().map(|row| (row, None));
        let skills = catalog
            .skills
            .iter()
            .filter(|row| row.user_invocable)
            .map(|row| {
                let skill = Skill {
                    name: row.name.clone(),
                    path: row.path.clone(),
                };
                (row, Some(skill))
            });
        // The engine looks for a command first, so a skill of the same name cannot be reached.
        let mut result: Vec<Command> = Vec::new();
        for (row, skill) in commands.chain(skills) {
            if row.name.is_empty() || result.iter().any(|known| known.name == row.name) {
                continue;
            }
            result.push(Command {
                name: row.name.clone(),
                description: row.description.clone(),
                hint: row.argument_hint.clone().filter(|hint| !hint.is_empty()),
                skill,
            });
        }
        Some(result)
    }

    /// The skills that the client lends to this chat, which the project's commands leave out.
    pub async fn lent_skills(&self, chat_id: &str) -> Result<Vec<Command>, BackendError> {
        let typed = json!({"query": LENT, "cursor": LENT.len(), "top_n": 100, "chat_id": chat_id});
        let call = EngineCall::post("/at-command-completion", typed);
        let reply = self.engine.call(call).await?;
        if !reply.is_success() {
            return Err(BackendError::Incompatible(reply.error_text()));
        }
        let mut found: Completions = parse("lent skills", &reply.body).unwrap_or_default();
        let skills = found.completions.iter().filter_map(|typed| {
            let name = typed.strip_prefix('/')?.to_owned();
            let row = found.completion_details.remove(typed)?;
            typed.starts_with(LENT).then(|| Command {
                description: row.description,
                hint: row.argument_hint.filter(|hint| !hint.is_empty()),
                skill: Some(Skill {
                    name: name.clone(),
                    path: None,
                }),
                name,
            })
        });
        Ok(skills.collect())
    }

    /// Applies the user's choice. Returns once the engine confirmed it.
    pub async fn set(
        &self,
        chat_id: &str,
        view: &ChatView,
        option: &str,
        value: &ConfigValue,
    ) -> Result<(), SettingError> {
        let ConfigValue::Choice(choice) = value else {
            return Err(SettingError::Invalid(format!(
                "`{option}` is not an on/off option"
            )));
        };
        if option == APPROVALS {
            return self.set_approvals(chat_id, choice).await;
        }
        let Some(mut patch) = self.patch(option, choice, &view.thread)? else {
            return Ok(());
        };
        let mut revision = match &view.settings_revision {
            Some(revision) => revision.clone(),
            None => self.settings(chat_id).await?.1,
        };
        let mut retried = false;
        loop {
            let reply = self.mutate(chat_id, &revision, &patch).await?;
            if reply.is_success() {
                return Ok(());
            }
            // Both mean that the change was based on settings that are no longer current.
            let outdated = reply.status == 409
                && matches!(
                    reply.body["reason"].as_str(),
                    Some("stale_revision" | "wrong_incarnation")
                );
            if !outdated || retried {
                return Err(SettingError::Refused(refusal(&reply)));
            }
            retried = true;
            let (thread, current) = self.settings(chat_id).await?;
            match self.patch(option, choice, &thread)? {
                Some(new) => patch = new,
                None => return Ok(()),
            }
            revision = reply.body["current_revision"]
                .as_str()
                .map_or(current, str::to_owned);
        }
    }

    /// The chat's settings and their revision, as the engine has them now.
    async fn settings(&self, chat_id: &str) -> Result<(Map<String, Value>, String), BackendError> {
        let mut state = read_topic(&self.engine, Topic::chat("chat.settings", chat_id)).await?;
        let revision = state["settings_revision"].as_str().map(str::to_owned);
        match (state["thread"].take(), revision) {
            (Value::Object(thread), Some(revision)) => Ok((thread, revision)),
            _ => Err(BackendError::Incompatible(
                "Refact did not report the chat's settings. Update or restart Refact.".into(),
            )),
        }
    }

    /// The change to send, or `None` when `choice` only names what the chat already has.
    fn patch(
        &self,
        option: &str,
        choice: &str,
        thread: &Map<String, Value>,
    ) -> Result<Option<Value>, SettingError> {
        let offers = read(&self.offers);
        let (offered, current) = match option {
            MODE => offers.mode_choices(thread),
            MODEL => offers.model_choices(thread),
            THOUGHT_LEVEL => offers.thought_choices(thread).ok_or_else(|| {
                SettingError::Invalid(format!(
                    "{} has no reasoning levels to choose from",
                    setting(thread, "model")
                ))
            })?,
            _ => {
                return Err(SettingError::Invalid(format!(
                    "Refact has no option `{option}`"
                )))
            }
        };
        if !offered.iter().any(|offer| offer.value == choice) {
            return if current.value == choice {
                Ok(None)
            } else {
                Err(SettingError::Invalid(format!(
                    "`{choice}` is not available for `{option}`"
                )))
            };
        }
        Ok(Some(match option {
            MODE => json!({"mode": choice}),
            MODEL => json!({"model": choice}),
            _ => thought_patch(choice, offers.model(setting(thread, "model"))),
        }))
    }

    async fn mutate(
        &self,
        chat_id: &str,
        revision: &str,
        patch: &Value,
    ) -> Result<EngineReply, BackendError> {
        let call = EngineCall::post(
            format!("/chats/{chat_id}/commands"),
            json!({
                "type": "set_params_versioned",
                "client_request_id": Uuid::new_v4(),
                "mutation": {
                    "expected_revision": revision,
                    "mutation_id": Uuid::new_v4(),
                    "patch": patch,
                },
            }),
        );
        match self.engine.call(call.clone()).await {
            // The mutation id makes the engine apply it once, however often it arrives.
            Err(BackendError::OutcomeUnknown(_)) => self.engine.call(call).await.map_err(|error| {
                BackendError::OutcomeUnknown(format!(
                    "Refact did not confirm the change, which may have been made: {error}"
                ))
            }),
            result => result,
        }
    }

    async fn set_approvals(&self, chat_id: &str, choice: &str) -> Result<(), SettingError> {
        let patch = match choice {
            ASK => json!({
                "auto_approve_editing_tools": false,
                "auto_approve_dangerous_commands": false,
                "autonomous_no_confirm": false,
            }),
            EDITS => json!({
                "auto_approve_editing_tools": true,
                "auto_approve_dangerous_commands": false,
                "autonomous_no_confirm": false,
            }),
            ALL => json!({
                "auto_approve_editing_tools": true,
                "auto_approve_dangerous_commands": true,
            }),
            _ => {
                return Err(SettingError::Invalid(format!(
                    "`{choice}` is not available for `{APPROVALS}`"
                )))
            }
        };
        let call = EngineCall::post(
            format!("/chats/{chat_id}/commands"),
            json!({
                "type": "set_params",
                "client_request_id": Uuid::new_v4(),
                "patch": patch,
            }),
        );
        match self.engine.call(call).await {
            Ok(reply) if reply.is_success() => Ok(()),
            Ok(reply) => Err(SettingError::Refused(refusal(&reply))),
            Err(BackendError::OutcomeUnknown(reason)) => {
                let made = self
                    .settings(chat_id)
                    .await
                    .is_ok_and(|(thread, _)| approvals(&thread) == choice);
                if made {
                    Ok(())
                } else {
                    Err(BackendError::OutcomeUnknown(reason).into())
                }
            }
            Err(error) => Err(error.into()),
        }
    }
}

impl Offers {
    fn options(&self, thread: &Map<String, Value>) -> Vec<ConfigOption> {
        let select = |id: &str, name: &str, category, (mut choices, current): Choices| {
            let current_value = current.value.clone();
            if !choices.iter().any(|choice| choice.value == current.value) {
                choices.push(current);
            }
            ConfigOption {
                id: id.into(),
                name: name.into(),
                description: None,
                category,
                kind: ConfigKind::Select {
                    current: current_value,
                    choices,
                    recommended: None,
                },
            }
        };
        let mode = select(
            MODE,
            "Mode",
            ConfigCategory::Mode,
            self.mode_choices(thread),
        );
        let mut model = select(
            MODEL,
            "Model",
            ConfigCategory::Model,
            self.model_choices(thread),
        );
        if let ConfigKind::Select {
            recommended, ..
        } = &mut model.kind
        {
            *recommended = self
                .caps
                .as_ref()
                .map(|caps| caps.chat_default_model.clone())
                .filter(|id| self.model(id).is_some_and(|model| model.enabled));
        }
        let thought_level = self.thought_choices(thread).map(|choices| {
            select(
                THOUGHT_LEVEL,
                "Reasoning",
                ConfigCategory::ThoughtLevel,
                choices,
            )
        });
        let mut approvals = select(
            APPROVALS,
            "Approvals",
            ConfigCategory::Other,
            approval_choices(thread),
        );
        approvals.description = Some("What the agent may do without asking you first".into());
        [Some(mode), Some(model), thought_level, Some(approvals)]
            .into_iter()
            .flatten()
            .collect()
    }

    fn mode_choices(&self, thread: &Map<String, Value>) -> Choices {
        let modes = self.modes.iter().flat_map(|catalog| &catalog.modes);
        let offered = modes
            .filter(|mode| !mode.id.is_empty())
            .map(|mode| Choice {
                value: mode.id.clone(),
                name: if mode.title.is_empty() {
                    mode.id.clone()
                } else {
                    mode.title.clone()
                },
                description: mode_description(mode),
                mode: Some(mode_kind(mode)),
                ..Choice::default()
            })
            .collect();
        (offered, plain(setting(thread, "mode")))
    }

    fn model_choices(&self, thread: &Map<String, Value>) -> Choices {
        let choice = |id: &str, model: &Model| Choice {
            value: id.to_owned(),
            name: model.title(id),
            group: id
                .split_once('/')
                .map(|(provider, _)| provider_name(provider)),
            efforts: model.efforts().to_vec(),
            ..Choice::default()
        };
        // Ids start with the provider, so sorting by id keeps each provider together.
        let models = self.caps.iter().flat_map(|caps| &caps.chat_models);
        let offered = models
            .filter(|(_, model)| model.enabled)
            .map(|(id, model)| choice(id, model))
            .collect();
        let id = setting(thread, "model");
        let current = match self.model(id) {
            Some(model) => choice(id, model),
            None => plain(id),
        };
        (offered, current)
    }

    /// `None` when the current model has nothing to choose from.
    fn thought_choices(&self, thread: &Map<String, Value>) -> Option<Choices> {
        let model = self.model(setting(thread, "model"))?;
        let efforts = model.efforts();
        if efforts.is_empty() && !model.has_budget() {
            return None;
        }
        let mut offered = vec![Choice {
            description: default_effort(thread),
            ..named(DEFAULT_EFFORT, "Default")
        }];
        if efforts.is_empty() {
            offered.push(named(THINKING_OFF, "Off"));
            offered.push(named(THINKING_ON, "On"));
        }
        offered.extend(
            efforts
                .iter()
                .map(|effort| named(effort, &effort_name(effort))),
        );
        // In the order in which the engine considers them.
        let budget = thread.get("thinking_budget").and_then(Value::as_u64);
        let effort = Some(setting(thread, "reasoning_effort"))
            .filter(|effort| !effort.is_empty() && !efforts.is_empty());
        let boost = thread.get("boost_reasoning").and_then(Value::as_bool);
        let current = match (budget.filter(|_| model.has_budget()), effort, boost) {
            (Some(tokens), _, _) => named(THINKING_BUDGET, &format!("{tokens} thinking tokens")),
            (None, Some(effort), _) => named(effort, &effort_name(effort)),
            (None, None, Some(false)) => named(THINKING_OFF, "Off"),
            (None, None, Some(true)) => match efforts {
                [] => named(THINKING_ON, "On"),
                [.., last] => {
                    let medium = efforts.iter().find(|effort| *effort == "medium");
                    let effort = medium.unwrap_or(last);
                    named(effort, &effort_name(effort))
                }
            },
            (None, None, None) => named(DEFAULT_EFFORT, "Default"),
        };
        Some((offered, current))
    }
}

/// What can be chosen, and what the chat has now, which may not be among it.
type Choices = (Vec<Choice>, Choice);

fn named(value: &str, name: &str) -> Choice {
    Choice {
        value: value.into(),
        name: name.into(),
        ..Choice::default()
    }
}

/// A value without a name of its own. A chat has no model before one is set up.
fn plain(value: &str) -> Choice {
    named(value, if value.is_empty() { "Not set" } else { value })
}

fn setting<'a>(thread: &'a Map<String, Value>, name: &str) -> &'a str {
    thread.get(name).and_then(Value::as_str).unwrap_or_default()
}

fn flag(settings: &Map<String, Value>, name: &str) -> bool {
    settings.get(name).and_then(Value::as_bool).unwrap_or(false)
}

/// In a project under Git the engine never asks before an edit, and nowhere before a harmless command.
fn approval_choices(thread: &Map<String, Value>) -> Choices {
    let offered = [
        (
            ASK,
            "Ask before risky steps",
            "Before commands that can do harm, and before edits in a project without Git",
        ),
        (
            EDITS,
            "Edit files without asking",
            "Asks only before commands that can do harm",
        ),
        (
            ALL,
            "Run everything without asking",
            "Also commands that can do harm",
        ),
    ];
    let offered = offered.map(|(value, name, description)| Choice {
        description: Some(description.into()),
        ..named(value, name)
    });
    (offered.into(), plain(approvals(thread)))
}

/// `autonomous_no_confirm`, which background chats have, approves commands as well.
fn approvals(thread: &Map<String, Value>) -> &'static str {
    if flag(thread, "auto_approve_dangerous_commands") || flag(thread, "autonomous_no_confirm") {
        ALL
    } else if flag(thread, "auto_approve_editing_tools") {
        EDITS
    } else {
        ASK
    }
}

/// Switching to a mode also sets the approvals it comes with, which the user should know before.
fn mode_description(mode: &Mode) -> Option<String> {
    let approvals = match approvals(&mode.thread_defaults) {
        ALL => "Runs everything without asking.",
        EDITS => "Edits files without asking.",
        _ => "",
    };
    let description = mode.description.trim();
    let text = match (description, approvals) {
        ("", note) => note.to_owned(),
        (_, "") => description.to_owned(),
        _ if description.ends_with(['.', '!', '?', '…']) => format!("{description} {approvals}"),
        _ => format!("{description}. {approvals}"),
    };
    (!text.is_empty()).then_some(text)
}

fn mode_kind(mode: &Mode) -> ModeKind {
    match approvals(&mode.thread_defaults) {
        _ if mode.id == "plan" => ModeKind::Plan,
        ALL => ModeKind::FullAccess,
        _ => ModeKind::Standard,
    }
}

fn default_effort(thread: &Map<String, Value>) -> Option<String> {
    let baseline = thread.get("generation_baseline")?.as_object()?;
    let effort = setting(baseline, "reasoning_effort");
    (setting(baseline, "model") == setting(thread, "model") && !effort.is_empty())
        .then(|| format!("Set in Refact: {}", effort_name(effort)))
}

fn thought_patch(choice: &str, model: Option<&Model>) -> Value {
    let has_efforts = model.is_some_and(|model| !model.efforts().is_empty());
    match choice {
        DEFAULT_EFFORT => {
            json!({"reasoning_effort": null, "boost_reasoning": null, "thinking_budget": null})
        }
        THINKING_OFF if !has_efforts => json!({"boost_reasoning": false, "thinking_budget": null}),
        THINKING_ON if !has_efforts => {
            json!({"boost_reasoning": true, "thinking_budget": null, "temperature": null})
        }
        // A budget would win over the effort, and reasoning models accept no temperature.
        effort => json!({"reasoning_effort": effort, "thinking_budget": null, "temperature": null}),
    }
}

fn effort_name(effort: &str) -> String {
    match effort {
        "xhigh" => "Extra high".into(),
        _ => capitalized(effort),
    }
}

fn provider_name(id: &str) -> String {
    id.split(['_', '-'])
        .filter(|word| !word.is_empty())
        .map(|word| match word {
            "deepseek" => "DeepSeek".into(),
            "github" => "GitHub".into(),
            "litellm" => "LiteLLM".into(),
            "lmstudio" => "LM Studio".into(),
            "minimax" => "MiniMax".into(),
            "openai" => "OpenAI".into(),
            "opencode" => "OpenCode".into(),
            "openrouter" => "OpenRouter".into(),
            "vllm" => "vLLM".into(),
            "xai" => "xAI".into(),
            _ => capitalized(word),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn capitalized(word: &str) -> String {
    let mut chars = word.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

fn refusal(reply: &EngineReply) -> String {
    let reason = reply.body["reason"]
        .as_str()
        .or_else(|| reply.body["code"].as_str());
    match reason {
        Some("model_unavailable") => "This model is not available any more.".into(),
        Some("mode_unavailable") => "This mode is not available any more.".into(),
        Some("reasoning_mode_unavailable") => {
            "This reasoning level does not work in this chat. Choose another one.".into()
        }
        Some("draft_settings_limits") => {
            "The chat's limits do not fit this model. Adjust them in Refact first.".into()
        }
        Some("stale_revision" | "wrong_incarnation" | "model_configuration_changed") => {
            "The chat's settings were changed at the same time. Try again.".into()
        }
        Some("mutation_capacity" | "revision_exhausted") => {
            "Refact accepts no more settings changes for this chat until it is reopened.".into()
        }
        Some("settings_scope_not_allowed") => {
            "Refact manages the settings of this chat, so they cannot be changed here.".into()
        }
        _ => reply.error_text(),
    }
}

#[cfg(test)]
mod tests;
