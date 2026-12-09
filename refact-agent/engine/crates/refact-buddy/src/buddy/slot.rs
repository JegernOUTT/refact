//! Buddy's state in a `GlobalContext`, kept in the `BuddySlot` core provides for it
//! (`crate::wiring::buddy`).

use std::sync::Arc;

use tokio::sync::Mutex as AMutex;

use crate::wiring::buddy::BuddySlot;

use super::actor::BuddyService;
use super::attribution::SinkAttribution;
use crate::event_bus::buddy::BuddyBusTasks;

/// Buddy's per-engine state (formerly the `buddy`, `buddy_sink_attribution` and `event_bus_buddy`
/// fields of `GlobalContext`).
#[derive(Default)]
struct BuddyEngineState {
    service: Arc<AMutex<Option<BuddyService>>>,
    sink_attribution: Arc<SinkAttribution>,
    bus_tasks: BuddyBusTasks,
}

/// Buddy's view of the slot every `GlobalContext` (and `AppState::buddy`) keeps for it.
pub trait BuddySlotExt {
    /// The engine's running Buddy service, if one runs.
    fn service(&self) -> &Arc<AMutex<Option<BuddyService>>>;
}

impl BuddySlotExt for BuddySlot {
    fn service(&self) -> &Arc<AMutex<Option<BuddyService>>> {
        &state(self).service
    }
}

/// Which chats' events the engine's Buddy event sink admits.
pub(crate) fn sink_attribution(slot: &BuddySlot) -> &Arc<SinkAttribution> {
    &state(slot).sink_attribution
}

/// The engine's Buddy event-bus topic tasks.
pub(crate) fn bus_tasks(slot: &BuddySlot) -> &BuddyBusTasks {
    &state(slot).bus_tasks
}

fn state(slot: &BuddySlot) -> &BuddyEngineState {
    slot.get_or_init(BuddyEngineState::default)
}
