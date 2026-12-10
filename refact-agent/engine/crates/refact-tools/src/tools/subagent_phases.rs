//! What is left of the gather-files subagent phase: helpers that only tests still use.
#![cfg(test)]

use std::path::PathBuf;

use crate::call_validation::{ChatContent, ChatMessage};
use crate::worktrees::scope::ExecutionScope;

pub const MAX_GATHER_SEED_TOTAL_CHARS: usize = 32_000;
pub const MAX_GATHER_SEED_USER_MSG_CHARS: usize = 4_000;
pub const MAX_GATHER_SEED_ASSISTANT_MSG_CHARS: usize = 4_000;
pub const MAX_GATHER_SEED_TOOL_MSG_CHARS: usize = 2_000;

pub fn resolve_gathered_file_path_with_scope(
    execution_scope: Option<&ExecutionScope>,
    file_str: &str,
) -> Option<PathBuf> {
    let Some(scope) = execution_scope.filter(|scope| scope.is_enforced()) else {
        return None;
    };

    match scope.resolve_existing_path(&PathBuf::from(file_str)) {
        Ok(scoped) if scoped.path.is_file() => Some(scoped.path),
        Ok(scoped) => {
            tracing::warn!(
                "file-gathering skipped non-file path '{}' resolved to '{}'",
                file_str,
                scoped.path.display()
            );
            None
        }
        Err(err) => {
            tracing::warn!(
                "file-gathering failed to resolve scoped path '{}': {}",
                file_str,
                err
            );
            None
        }
    }
}

fn cap_seed_text(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let kept: String = text.chars().take(max_chars).collect();
    format!("{}\n...[truncated for gather seed]", kept)
}

/// Convert the parent transcript into a bounded, tool-plumbing-free seed.
///
/// User messages are always kept (they define the task). Assistant text and
/// tool outputs are included newest-first within the remaining budget, then
/// re-emitted in chronological order. Tool outputs become plain assistant
/// text so the seed never carries dangling tool_call pairings, and images
/// are replaced with placeholders.
pub fn build_gather_seed_messages(external_messages: &[ChatMessage]) -> Vec<ChatMessage> {
    struct SeedItem {
        role: &'static str,
        text: String,
    }

    let mut items: Vec<SeedItem> = Vec::new();
    for msg in external_messages {
        let text = msg.content.to_text_with_image_placeholders();
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let item = match msg.role.as_str() {
            "user" => SeedItem {
                role: "user",
                text: cap_seed_text(trimmed, MAX_GATHER_SEED_USER_MSG_CHARS),
            },
            "assistant" => SeedItem {
                role: "assistant",
                text: cap_seed_text(trimmed, MAX_GATHER_SEED_ASSISTANT_MSG_CHARS),
            },
            "tool" => SeedItem {
                role: "assistant",
                text: format!(
                    "Tool result:\n{}",
                    cap_seed_text(trimmed, MAX_GATHER_SEED_TOOL_MSG_CHARS)
                ),
            },
            _ => continue,
        };
        items.push(item);
    }

    let user_budget: usize = items
        .iter()
        .filter(|item| item.role == "user")
        .map(|item| item.text.chars().count())
        .sum();
    let mut remaining = MAX_GATHER_SEED_TOTAL_CHARS.saturating_sub(user_budget);

    let mut included: Vec<bool> = items.iter().map(|item| item.role == "user").collect();
    for (pos, item) in items.iter().enumerate().rev() {
        if included[pos] {
            continue;
        }
        let cost = item.text.chars().count();
        if cost <= remaining {
            remaining -= cost;
            included[pos] = true;
        }
    }

    let dropped = included.iter().filter(|kept| !**kept).count();
    let mut out: Vec<ChatMessage> = Vec::new();
    if dropped > 0 {
        out.push(ChatMessage {
            role: "assistant".to_string(),
            content: ChatContent::SimpleText(format!(
                "[{} earlier conversation message(s) omitted to fit the gather seed budget]",
                dropped
            )),
            ..Default::default()
        });
    }
    for (pos, item) in items.iter().enumerate() {
        if !included[pos] {
            continue;
        }
        let message = ChatMessage {
            role: item.role.to_string(),
            content: ChatContent::SimpleText(item.text.clone()),
            ..Default::default()
        };
        out.push(message);
    }
    out
}

mod tests {
    use super::*;

    fn msg(role: &str, text: &str) -> ChatMessage {
        ChatMessage {
            role: role.to_string(),
            content: ChatContent::SimpleText(text.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn gather_seed_drops_oldest_non_user_when_over_budget() {
        let big = "x".repeat(MAX_GATHER_SEED_TOOL_MSG_CHARS);
        let mut external = vec![msg("user", "task statement")];
        for _ in 0..40 {
            external.push(msg("tool", &big));
        }
        let seed = build_gather_seed_messages(&external);
        let total: usize = seed
            .iter()
            .map(|m| m.content.content_text_only().chars().count())
            .sum();
        assert!(total <= MAX_GATHER_SEED_TOTAL_CHARS + 200);
        assert!(seed
            .first()
            .unwrap()
            .content
            .content_text_only()
            .contains("omitted"));
        assert_eq!(
            seed.iter().filter(|m| m.role == "user").count(),
            1,
            "user message must survive budget pressure"
        );
    }

}
