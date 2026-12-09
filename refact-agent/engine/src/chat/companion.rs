//! Predicates for Buddy companion chats that the chat runtime needs (moved from
//! `buddy::companion`; companion creation and its context stay in Buddy).

use crate::chat::types::ThreadParams;

pub fn is_companion(thread: &ThreadParams) -> bool {
    thread.buddy_meta.as_ref().is_some_and(|meta| {
        meta.buddy_chat_kind == "companion"
            || meta.source_chat_id.is_some()
            || meta.source_project.is_some()
            || meta.source_created_at.is_some()
    })
}

pub fn command_allowed(command: &refact_chat_api::ChatCommand) -> bool {
    matches!(
        command,
        refact_chat_api::ChatCommand::UserMessage { .. }
            | refact_chat_api::ChatCommand::Abort { .. }
    )
}
