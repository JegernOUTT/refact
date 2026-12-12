use chrono::{DateTime, Utc};
use refact_core::chat_types::ChatMessage;
use serde::{Deserialize, Serialize};

const MARKER: &str = "refact_codex_mode";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CodexMode {
    Standard,
    Persistent,
    Ultra,
}

impl CodexMode {
    pub fn selection(value: &str) -> Option<Self> {
        match value {
            "persistent" => Some(Self::Persistent),
            "ultra" => Some(Self::Ultra),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnNotice {
    pub run: u64,
    pub mode: CodexMode,
    pub now: DateTime<Utc>,
    pub deadline: Option<DateTime<Utc>>,
    pub refresh_at: Option<DateTime<Utc>>,
    pub announce: bool,
}

impl TurnNotice {
    pub fn is_marker(message: &ChatMessage) -> bool {
        message.role == "cd_instruction" && message.tool_call_id == MARKER
    }

    pub fn read(message: &ChatMessage) -> Option<Self> {
        if !Self::is_marker(message) {
            return None;
        }
        serde_json::from_value(message.extra.get(MARKER)?.clone()).ok()
    }

    pub fn message(self) -> ChatMessage {
        let mut message = ChatMessage::new("cd_instruction".into(), String::new());
        message.message_id = uuid::Uuid::new_v4().to_string();
        message.tool_call_id = MARKER.into();
        message.extra.insert(MARKER.into(), serde_json::json!(self));
        message
    }

    // Only typed state, never transcript text, may become developer guidance.
    pub fn render(self) -> String {
        const FORMAT: &str = "%Y-%m-%d %H:%M:%S UTC";
        match self.mode {
            CodexMode::Standard => "Persistent and Ultra modes are off. Disregard earlier mode-specific deadlines and delegation guidance.".into(),
            CodexMode::Ultra => "Ultra mode is active for this turn. Persistent mode is off. Proactively delegate suitable independent work in parallel using the subagent tool when available and allowed. Give each child a bounded task, avoid overlapping edits, and verify and integrate their results before finishing. Do simple or tightly coupled work directly. Respect user constraints, tool permissions and approval requirements.".into(),
            CodexMode::Persistent => {
                let mut text = String::new();
                if self.announce {
                    text.push_str("<persistent_mode>Persistent mode is active for this turn. Ultra mode is off. Work toward the requested outcome across tool calls. Check assumptions, test your work and try other approaches when checks fail. Incorporate feedback, then resume unfinished work. Use the time available for useful improvements, not busy work. Stop when complete, blocked or asked to stop. Respect all permissions, approvals and local limits. Use the current time reminders and, when allowed, the wait tool with a duration target to wait between checks.</persistent_mode>\n");
                }
                if let Some(deadline) = self.deadline {
                    text.push_str(&format!("The current task deadline is {}.\n", deadline.format(FORMAT)));
                }
                text.push_str(&format!("<current_time_reminder>It is {}.</current_time_reminder>", self.now.format(FORMAT)));
                text
            }
        }
    }
}
