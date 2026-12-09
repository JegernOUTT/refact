//! Privacy settings and the file-watcher fan-out (moved from `event_bus::state_topics`).

use crate::event_bus_core::keyed::ChangeSignal;

pub(crate) static PRIVACY_CHANGED: ChangeSignal = ChangeSignal::new();

#[cfg(test)]
std::thread_local! {
    pub(crate) static ON_PRIVACY_CHANGED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) fn privacy_changed() {
    PRIVACY_CHANGED.bump();
    #[cfg(test)]
    if let Some(observer) = ON_PRIVACY_CHANGED.with(|slot| slot.borrow_mut().take()) {
        observer();
    }
}

pub(crate) fn paths_changed(event: &notify::Event) {
    super::workspace::paths_changed(event);
    super::work::paths_changed(event);
}
