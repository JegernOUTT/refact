//! Background agents grouped under the chats that launched them. Moved down from
//! `tools::tool_agent_interact` (now in `refact-agents-rt`): the agent-roster event-bus topic
//! walks the same tree.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::agents::types::BackgroundAgent;

pub fn records_from_chats<'a>(
    all: &[BackgroundAgent],
    chat_ids: impl IntoIterator<Item = &'a str>,
) -> Vec<(BackgroundAgent, usize)> {
    let mut by_parent: HashMap<&str, Vec<&BackgroundAgent>> = HashMap::new();
    for record in all {
        by_parent
            .entry(record.parent_chat_id.as_str())
            .or_default()
            .push(record);
    }
    for records in by_parent.values_mut() {
        records.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then(a.agent_id.cmp(&b.agent_id))
        });
    }
    let mut pending = chat_ids
        .into_iter()
        .map(|chat_id| (chat_id.to_string(), 0usize))
        .collect::<VecDeque<_>>();
    let mut seen_chats = HashSet::new();
    let mut seen_agents = HashSet::new();
    let mut result = Vec::new();
    while let Some((parent_chat_id, depth)) = pending.pop_front() {
        if !seen_chats.insert(parent_chat_id.clone()) {
            continue;
        }
        for record in by_parent.get(parent_chat_id.as_str()).into_iter().flatten() {
            if !seen_agents.insert(record.agent_id.clone()) {
                continue;
            }
            if let Some(child_chat_id) = &record.child_chat_id {
                pending.push_back((child_chat_id.clone(), depth + 1));
            }
            result.push(((*record).clone(), depth));
        }
    }
    result
}
