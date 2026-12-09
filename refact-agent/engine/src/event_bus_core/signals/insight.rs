//! Knowledge, code-intel, scheduler and usage topics (moved from `event_bus::insight_topics`).

use crate::event_bus_core::keyed::ChangeSignal;

pub(crate) static GRAPH_CHANGED: ChangeSignal = ChangeSignal::new();
pub(crate) static KNOWLEDGE_CHANGED: ChangeSignal = ChangeSignal::new();
pub(crate) static AUTOMATION_CHANGED: ChangeSignal = ChangeSignal::new();
pub(crate) static USAGE_CHANGED: ChangeSignal = ChangeSignal::new();
