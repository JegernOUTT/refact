//! Apps catalog and view topics (moved from `event_bus::apps_topics`).

use crate::event_bus_core::keyed::ChangeSignal;

pub(crate) static CATALOG: ChangeSignal = ChangeSignal::new();
pub(crate) static CHANGE: ChangeSignal = ChangeSignal::new();
pub(crate) static MEMBERSHIP: ChangeSignal = ChangeSignal::new();

pub(crate) fn store_changed() {
    CATALOG.bump();
    CHANGE.bump();
    MEMBERSHIP.bump();
}
