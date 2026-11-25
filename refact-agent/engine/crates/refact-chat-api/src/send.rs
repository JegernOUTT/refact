use serde::{Deserialize, Serialize};

use crate::versioned_settings::{SettingsMutationId, SettingsRevision};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsMutationRequest {
    pub expected_revision: SettingsRevision,
    pub mutation_id: SettingsMutationId,
    pub patch: serde_json::Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevisionSendSettings {
    pub revision: SettingsRevision,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingSendSettings {
    pub pending_patch: SettingsMutationRequest,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SendSettings {
    Revision(RevisionSendSettings),
    Pending(PendingSendSettings),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SendRequest {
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
    pub settings: SendSettings,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetParamsVersionedRequest {
    pub client_request_id: String,
    pub mutation: SettingsMutationRequest,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenChatRequest {
    pub client_request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum VersionedCommand {
    UserMessageVersioned(SendRequest),
    SetParamsVersioned(SetParamsVersionedRequest),
    OpenChat(OpenChatRequest),
}

pub const LEGACY_SEND_TYPE: &str = "user_message";

pub fn is_versioned_command_type(kind: &str) -> bool {
    matches!(
        kind,
        "user_message_versioned" | "set_params_versioned" | "open_chat"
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const REV: &str = "123456789abc4def8abc123456789abc.0000000000000001";
    const MUTATION: &str = "12345678-9abc-4def-8abc-123456789abc";

    #[test]
    fn strict_send_decodes_both_settings_forms_and_rejects_unknown_fields() {
        let revision: VersionedCommand = serde_json::from_value(json!({
            "type": "user_message_versioned", "client_request_id": "r1", "content": "hi",
            "settings": {"revision": REV},
        }))
        .unwrap();
        let VersionedCommand::UserMessageVersioned(send) = revision else {
            panic!("expected send")
        };
        assert!(matches!(send.settings, SendSettings::Revision(_)));
        assert!(!send.priority);

        let pending: VersionedCommand = serde_json::from_value(json!({
            "type": "user_message_versioned", "client_request_id": "r2", "content": "hi",
            "priority": true,
            "settings": {"pending_patch": {"expected_revision": REV, "mutation_id": MUTATION, "patch": {"model": "m"}}},
        }))
        .unwrap();
        let VersionedCommand::UserMessageVersioned(send) = pending else {
            panic!("expected send")
        };
        assert!(send.priority);
        assert!(matches!(send.settings, SendSettings::Pending(_)));

        for invalid in [
            json!({"type": "user_message_versioned", "client_request_id": "r", "content": "hi",
                "settings": {"revision": REV}, "supervision_guard": {}}),
            json!({"type": "user_message_versioned", "client_request_id": "r", "content": "hi",
                "settings": {"revision": REV}, "native_approval_guard": {}}),
            json!({"type": "user_message_versioned", "client_request_id": "r", "content": "hi",
                "settings": {"revision": REV, "pending_patch": {"expected_revision": REV, "mutation_id": MUTATION, "patch": {}}}}),
            json!({"type": "user_message_versioned", "client_request_id": "r", "content": "hi"}),
            json!({"type": "user_message_versioned", "client_request_id": "r", "content": "hi",
                "settings": {"revision": "1"}}),
            json!({"type": "user_message", "client_request_id": "r", "content": "hi",
                "settings": {"revision": REV}}),
        ] {
            assert!(
                serde_json::from_value::<VersionedCommand>(invalid.clone()).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn open_chat_and_settings_commands_are_strict() {
        let open: VersionedCommand = serde_json::from_value(json!({
            "type": "open_chat", "client_request_id": "o", "seed": {"mode": "agent"},
        }))
        .unwrap();
        assert!(matches!(
            open,
            VersionedCommand::OpenChat(OpenChatRequest {
                seed: Some(_),
                ..
            })
        ));
        let set: VersionedCommand = serde_json::from_value(json!({
            "type": "set_params_versioned", "client_request_id": "s",
            "mutation": {"expected_revision": REV, "mutation_id": MUTATION, "patch": {"temperature": 1}},
        }))
        .unwrap();
        assert!(matches!(set, VersionedCommand::SetParamsVersioned(_)));
        assert!(serde_json::from_value::<VersionedCommand>(json!({
            "type": "open_chat", "client_request_id": "o", "priority": true,
        }))
        .is_err());
        assert!(serde_json::from_value::<VersionedCommand>(json!({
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
