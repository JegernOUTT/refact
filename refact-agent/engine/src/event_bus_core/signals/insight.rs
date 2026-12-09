//! Knowledge, code-intel, scheduler and usage topics (moved from `event_bus::insight_topics`).

use crate::event_bus_core::keyed::ChangeSignal;

pub static GRAPH_CHANGED: ChangeSignal = ChangeSignal::new();
pub static KNOWLEDGE_CHANGED: ChangeSignal = ChangeSignal::new();
pub static AUTOMATION_CHANGED: ChangeSignal = ChangeSignal::new();
pub static USAGE_CHANGED: ChangeSignal = ChangeSignal::new();
