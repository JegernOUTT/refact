//! Work, causal, attention, metrics and organization topics (moved from `event_bus::work_topics`).

use std::path::PathBuf;

use crate::event_bus_core::keyed::ChangeSignal;

pub static WORK_CHANGED: ChangeSignal = ChangeSignal::new();
pub static CAUSAL_CHANGED: ChangeSignal = ChangeSignal::new();
pub static ATTENTION_CHANGED: ChangeSignal = ChangeSignal::new();
pub static METRICS_CHANGED: ChangeSignal = ChangeSignal::new();
pub static ORGANIZATION_CHANGED: ChangeSignal = ChangeSignal::new();
pub static CALLER_CHANGED: ChangeSignal = ChangeSignal::new();

pub fn session_changed() {
    CALLER_CHANGED.bump();
    ORGANIZATION_CHANGED.bump();
}

#[derive(Clone, Debug)]
pub struct BoardEvent {
    pub path: PathBuf,
    pub removed: bool,
}

#[cfg(any(test, feature = "test-support"))]
impl From<PathBuf> for BoardEvent {
    fn from(path: PathBuf) -> Self {
        Self {
            path,
            removed: false,
        }
    }
}

pub type BoardEvents = tokio::sync::broadcast::Sender<BoardEvent>;

pub fn board_events() -> &'static BoardEvents {
    static EVENTS: std::sync::OnceLock<BoardEvents> = std::sync::OnceLock::new();
    EVENTS.get_or_init(|| tokio::sync::broadcast::channel(256).0)
}

pub fn paths_changed(event: &notify::Event) {
    use notify::event::{ModifyKind, RenameMode};
    use notify::EventKind;

    let change = matches!(
        event.kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
    );
    let ambiguous = matches!(event.kind, EventKind::Any | EventKind::Other);
    for (position, path) in event.paths.iter().enumerate() {
        let tasks_root = path.ends_with(".refact/tasks");
        if !(change || (tasks_root && ambiguous)) {
            continue;
        }
        if path.file_name().is_some_and(|file| file == "board.yaml")
            || tasks_root
            || path
                .parent()
                .is_some_and(|parent| parent.ends_with(".refact/tasks"))
        {
            let removed = match event.kind {
                EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(RenameMode::From)) => {
                    true
                }
                EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => position == 0,
                EventKind::Modify(ModifyKind::Name(RenameMode::Any | RenameMode::Other)) => {
                    tasks_root
                }
                _ => false,
            };
            let _ = board_events().send(BoardEvent {
                path: path.clone(),
                removed,
            });
        } else if path.ends_with(".refact/organization.sqlite") {
            ORGANIZATION_CHANGED.bump();
        }
    }
}
