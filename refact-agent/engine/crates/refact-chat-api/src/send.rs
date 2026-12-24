use serde::{Deserialize, Serialize};

use crate::versioned_settings::{SettingsMutationId, SettingsRevision};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsMutationRequest {
    pub expected_revision: SettingsRevision,
    pub mutation_id: SettingsMutationId,
    pub patch: serde_json::Value,
}

fn ignore_author<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<(), D::Error> {
    serde::de::IgnoredAny::deserialize(deserializer).map(|_| ())
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SendRequest {
    #[serde(
        default,
        rename = "author",
        deserialize_with = "ignore_author",
        skip_serializing
    )]
    pub ignored_author: (),
    pub client_request_id: String,
    #[serde(default)]
    pub priority: bool,
    pub content: serde_json::Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_files: Vec<serde_json::Value>,
    #[serde(default)]
    pub suppress_auto_enrichment: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub app_context_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_settings_token: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetParamsVersionedRequest {
    pub client_request_id: String,
    pub mutation: SettingsMutationRequest,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateChatRequest {
    pub client_request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreateChatStatus {
    Created,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateChatResponse {
    pub status: CreateChatStatus,
    pub chat_id: String,
    pub settings_revision: SettingsRevision,
    pub client_request_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenChatRequest {
    pub client_request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<serde_json::Value>,
    #[serde(
        default,
        deserialize_with = "resume_worker_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub resume_worker: Option<String>,
}

fn resume_worker_id<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveDraftSettingsRequest {
    pub client_request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_settings_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdoptGoalWorkRequest {
    pub client_request_id: String,
    pub work_id: String,
    pub custody_revision: i64,
    pub state_revision: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadGoalWorkRequest {
    pub client_request_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TypedCommand {
    UserMessage(SendRequest),
    SetParamsVersioned(SetParamsVersionedRequest),
    OpenChat(OpenChatRequest),
    ResolveDraftSettings(ResolveDraftSettingsRequest),
    AdoptGoalWork(AdoptGoalWorkRequest),
    ReadGoalWork(ReadGoalWorkRequest),
}

pub fn is_typed_command_type(kind: &str) -> bool {
    matches!(
        kind,
        "user_message"
            | "set_params_versioned"
            | "open_chat"
            | "resolve_draft_settings"
            | "adopt_goal_work"
            | "read_goal_work"
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SendEventTopic {
    #[serde(rename = "chat.settings")]
    Settings,
    #[serde(rename = "chat.submission")]
    Submission,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingsMutationStatus {
    Applied,
    Replayed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreparationStage {
    ExplicitContext,
    Hooks,
    Enrichment,
    Saving,
    ContactingProvider,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopDisposition {
    Signalled,
    Deferred,
    Idle,
    Refused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopDurability {
    NotRequired,
    Pending,
    Durable,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PersistenceState {
    Ok,
    Lagging,
    Gap,
    Error,
}

/// What a suspended prompt waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptWait {
    ToolApproval,
    Question,
    Ide,
    Timer,
    Agents,
    Readiness,
    PlannerPause,
    Browser,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptOutcomeKind {
    /// The model finished its reply.
    Completed,
    MaxTokens,
    /// The model or its provider refused to answer.
    Refused,
    /// The user rejected a tool call.
    Declined,
    Cancelled,
    Failed,
    /// Nothing reached the model.
    NotStarted,
    /// The engine cannot tell what became of the prompt.
    Unknown,
}

/// Work that goes on after the prompt itself has ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptContinuation {
    Goal,
}

/// How an accepted prompt ended. Every accepted prompt gets exactly one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptOutcome {
    pub kind: PromptOutcomeKind,
    /// Stable reason code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// Explanation for people.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// The provider's own value for the last reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation: Option<PromptContinuation>,
}

impl PromptOutcome {
    pub fn new(kind: PromptOutcomeKind) -> Self {
        Self {
            kind,
            code: None,
            message: None,
            finish_reason: None,
            last_message_id: None,
            continuation: None,
        }
    }

    pub fn with_code(kind: PromptOutcomeKind, code: impl Into<String>) -> Self {
        Self {
            code: Some(code.into()),
            ..Self::new(kind)
        }
    }

    pub fn explained(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into()).filter(|message: &String| !message.trim().is_empty());
        self
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SendEvent {
    SettingsApplied {
        mutation_id: SettingsMutationId,
        status: SettingsMutationStatus,
        result_revision: SettingsRevision,
        current_revision: SettingsRevision,
        changed: bool,
    },
    SettingsRejected {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mutation_id: Option<SettingsMutationId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        reason: String,
        current_revision: SettingsRevision,
        phase: String,
    },
    SubmissionAccepted {
        request_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_message_id: Option<String>,
        settings_revision: SettingsRevision,
        priority: bool,
    },
    SubmissionPreparing {
        request_id: String,
        stage: PreparationStage,
    },
    SubmissionSaved {
        request_id: String,
        message_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        journal_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        store_sequence: Option<u64>,
    },
    SubmissionDispatched {
        request_id: String,
        message_id: String,
    },
    SubmissionRejected {
        request_id: String,
        reason: String,
        phase: String,
        retryable: bool,
    },
    SubmissionCancelled {
        request_id: String,
        reason: String,
    },
    /// The prompt's turn is suspended, or goes on again when `waiting` is null.
    SubmissionWaiting {
        request_id: String,
        waiting: Option<PromptWait>,
    },
    /// The prompt is over: nothing that belongs to it follows.
    SubmissionFinished {
        request_id: String,
        outcome: PromptOutcome,
    },
    Stop {
        request_id: String,
        disposition: StopDisposition,
        durability: StopDurability,
    },
    Persistence {
        state: PersistenceState,
        live_version: u64,
        durable_version: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
}

impl SendEvent {
    pub fn topic(&self) -> SendEventTopic {
        match self {
            Self::SettingsApplied {
                ..
            }
            | Self::SettingsRejected {
                ..
            } => SendEventTopic::Settings,
            _ => SendEventTopic::Submission,
        }
    }

    pub fn request_id(&self) -> Option<&str> {
        match self {
            Self::SettingsRejected {
                request_id, ..
            } => request_id.as_deref(),
            Self::SubmissionAccepted {
                request_id, ..
            }
            | Self::SubmissionPreparing {
                request_id, ..
            }
            | Self::SubmissionSaved {
                request_id, ..
            }
            | Self::SubmissionDispatched {
                request_id, ..
            }
            | Self::SubmissionRejected {
                request_id, ..
            }
            | Self::SubmissionCancelled {
                request_id, ..
            }
            | Self::SubmissionWaiting {
                request_id, ..
            }
            | Self::SubmissionFinished {
                request_id, ..
            } => Some(request_id),
            Self::SettingsApplied {
                ..
            }
            | Self::Stop {
                ..
            }
            | Self::Persistence {
                ..
            } => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmissionState {
    Queued,
    Preparing,
    Saved,
    Dispatched,
    Rejected,
    Cancelled,
}

impl SubmissionState {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Rejected | Self::Cancelled)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmissionProjection {
    pub request_id: String,
    pub state: SubmissionState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<PromptWait>,
    /// Set once, when the prompt is over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<PromptOutcome>,
    /// The later prompt that took over this prompt's turn; both end together.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub joined_to: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const REV: &str = "123456789abc4def8abc123456789abc.0000000000000001";
    const MUTATION: &str = "12345678-9abc-4def-8abc-123456789abc";

    #[test]
    fn open_chat_and_settings_commands_are_strict() {
        let open: TypedCommand = serde_json::from_value(json!({
            "type": "open_chat", "client_request_id": "o", "seed": {"mode": "agent"},
        }))
        .unwrap();
        assert!(matches!(
            open,
            TypedCommand::OpenChat(OpenChatRequest {
                seed: Some(_),
                ..
            })
        ));
        let set: TypedCommand = serde_json::from_value(json!({
            "type": "set_params_versioned", "client_request_id": "s",
            "mutation": {"expected_revision": REV, "mutation_id": MUTATION, "patch": {"temperature": 1}},
        }))
        .unwrap();
        assert!(matches!(set, TypedCommand::SetParamsVersioned(_)));
        assert!(serde_json::from_value::<TypedCommand>(json!({
            "type": "open_chat", "client_request_id": "o", "priority": true,
        }))
        .is_err());
        assert!(serde_json::from_value::<TypedCommand>(json!({
            "type": "set_params_versioned", "client_request_id": "s",
            "mutation": {"expected_revision": REV, "mutation_id": MUTATION, "patch": {}, "extra": 1},
        }))
        .is_err());
    }

    #[test]
    fn send_events_carry_their_topic_and_request_identity() {
        let event = SendEvent::SubmissionSaved {
            request_id: "r".into(),
            message_id: "m".into(),
            journal_id: None,
            store_sequence: Some(3),
        };
        assert_eq!(event.topic(), SendEventTopic::Submission);
        assert_eq!(event.request_id(), Some("r"));
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            json!({"kind": "submission_saved", "request_id": "r", "message_id": "m", "store_sequence": 3})
        );
        let applied = SendEvent::SettingsApplied {
            mutation_id: serde_json::from_value(json!(MUTATION)).unwrap(),
            status: SettingsMutationStatus::Replayed,
            result_revision: REV.parse().unwrap(),
            current_revision: REV.parse().unwrap(),
            changed: false,
        };
        assert_eq!(applied.topic(), SendEventTopic::Settings);
        assert_eq!(
            serde_json::to_value(SendEventTopic::Settings).unwrap(),
            json!("chat.settings")
        );
        let roundtrip: SendEvent =
            serde_json::from_value(serde_json::to_value(&applied).unwrap()).unwrap();
        assert_eq!(roundtrip, applied);
        let waiting = |waiting| {
            serde_json::to_value(SendEvent::SubmissionWaiting {
                request_id: "r".into(),
                waiting,
            })
            .unwrap()
        };
        assert_eq!(
            waiting(Some(PromptWait::ToolApproval)),
            json!({"kind": "submission_waiting", "request_id": "r", "waiting": "tool_approval"})
        );
        assert_eq!(
            waiting(None),
            json!({"kind": "submission_waiting", "request_id": "r", "waiting": null})
        );
        let finished = SendEvent::SubmissionFinished {
            request_id: "r".into(),
            outcome: PromptOutcome {
                finish_reason: Some("stop".into()),
                last_message_id: Some("m9".into()),
                continuation: Some(PromptContinuation::Goal),
                ..PromptOutcome::new(PromptOutcomeKind::Completed)
            },
        };
        assert_eq!(finished.topic(), SendEventTopic::Submission);
        assert_eq!(finished.request_id(), Some("r"));
        assert_eq!(
            serde_json::to_value(&finished).unwrap(),
            json!({"kind": "submission_finished", "request_id": "r", "outcome": {
                "kind": "completed", "finish_reason": "stop", "last_message_id": "m9",
                "continuation": "goal"}})
        );
        let stop = SendEvent::Stop {
            request_id: "s".into(),
            disposition: StopDisposition::Signalled,
            durability: StopDurability::Pending,
        };
        assert_eq!(
            serde_json::to_value(&stop).unwrap(),
            json!({"kind": "stop", "request_id": "s", "disposition": "signalled", "durability": "pending"})
        );
    }
}
