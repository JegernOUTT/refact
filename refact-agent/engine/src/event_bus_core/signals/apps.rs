//! Apps catalog and view topics (moved from `event_bus::apps_topics`).

use crate::event_bus_core::keyed::ChangeSignal;

pub static CATALOG: ChangeSignal = ChangeSignal::new();
pub static CHANGE: ChangeSignal = ChangeSignal::new();
pub static MEMBERSHIP: ChangeSignal = ChangeSignal::new();

pub fn store_changed() {
    CATALOG.bump();
    CHANGE.bump();
    MEMBERSHIP.bump();
}
