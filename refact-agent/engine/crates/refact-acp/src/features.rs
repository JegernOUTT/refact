//! What the connected client can show and do, independent of the protocol version.

use std::collections::BTreeSet;

/// How the client shows live command output.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TerminalOutput {
    /// It has no display terminal: output becomes a code block in the tool call.
    #[default]
    None,
    /// v1 `_meta.terminal_info` / `terminal_output` / `terminal_exit` (Zed).
    Zed,
    /// The same, with `_meta.terminal_output_delta` for output (JetBrains).
    JetBrains,
}

/// How the client shows the sessions of child agents.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChildSessions {
    #[default]
    None,
    /// `subagent_update` and `session_message`.
    Standard,
    /// Air's earlier draft: `subagent_spawned` and `subagent_state_update`.
    AirDraft,
}

/// When a chat reads and writes files through the client, with the user's unsaved changes, and not
/// on disk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OpenFiles {
    /// With clients that are known to do this from their open buffers.
    #[default]
    Auto,
    /// With every client that has methods for it.
    On,
    Off,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Features {
    /// Stays the same when the client is updated.
    pub client_id: String,
    /// For people.
    pub client_name: String,
    pub client_version: String,
    pub read_files: bool,
    pub write_files: bool,
    pub terminal_output: TerminalOutput,
    pub child_sessions: ChildSessions,
    pub forms: bool,
    pub urls: bool,
    pub boolean_options: bool,
    pub notices: bool,
    pub compaction: bool,
    pub plan_updates: bool,
    /// A failure stays in the conversation as a record of its own, next to the error that ends the
    /// prompt. Every other client learns from that error alone why a prompt failed.
    pub failures: bool,
    /// Set for JetBrains Air: the extensions it declared under `_meta.jetbrains.air`.
    pub air: Option<BTreeSet<String>>,
}

impl Features {
    pub fn is_air(&self) -> bool {
        self.air.is_some()
    }

    pub fn air_has(&self, capability: &str) -> bool {
        self.air
            .as_ref()
            .is_some_and(|capabilities| capabilities.contains(capability))
    }
}
