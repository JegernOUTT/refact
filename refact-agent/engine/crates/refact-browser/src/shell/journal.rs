use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

const MAX_ACTIVITIES: usize = 256;
const BUCKET_MS: u64 = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HumanActivityKind {
    Pointer,
    Key,
    Wheel,
    Text,
    Navigate,
    Resize,
    Zoom,
    Dialog,
    Auth,
    FileChooser,
    Clipboard,
    Find,
    ContextMenu,
    OpenTab,
    CloseTab,
    SetAccess,
    Download,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanActivity {
    pub kind: HumanActivityKind,
    pub at_ms: u64,
    pub last_ms: u64,
    pub count: u32,
}

pub fn is_hover_only(moves_without_buttons: impl IntoIterator<Item = bool>) -> bool {
    let mut any = false;
    for hover in moves_without_buttons {
        if !hover {
            return false;
        }
        any = true;
    }
    any
}

#[derive(Default)]
struct State {
    batches: HashMap<String, Vec<String>>,
    human: HashMap<String, VecDeque<HumanActivity>>,
}

#[derive(Default)]
pub struct ActivityJournal(Mutex<State>);

impl ActivityJournal {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub fn agent_active(&self, tab_id: &str) -> bool {
        self.lock().batches.contains_key(tab_id)
    }

    pub fn active_batches(&self, tab_id: &str) -> Vec<String> {
        self.lock().batches.get(tab_id).cloned().unwrap_or_default()
    }

    pub fn start_agent(&self, tab_id: &str, batch_id: &str) {
        let mut state = self.lock();
        let batches = state.batches.entry(tab_id.to_owned()).or_default();
        if !batches.iter().any(|id| id == batch_id) {
            batches.push(batch_id.to_owned());
        }
    }

    pub fn end_agent(&self, tab_id: &str, batch_id: &str) {
        let mut state = self.lock();
        if let Some(batches) = state.batches.get_mut(tab_id) {
            batches.retain(|id| id != batch_id);
            if batches.is_empty() {
                state.batches.remove(tab_id);
            }
        }
    }

    pub fn record_human(&self, tab_id: &str, kind: HumanActivityKind) {
        self.record_human_at(tab_id, kind, super::events::now_ms());
    }

    fn record_human_at(&self, tab_id: &str, kind: HumanActivityKind, at_ms: u64) {
        let mut state = self.lock();
        let events = state.human.entry(tab_id.to_owned()).or_default();
        if let Some(bucket) = events
            .iter_mut()
            .rev()
            .take_while(|event| at_ms.saturating_sub(event.at_ms) < BUCKET_MS)
            .find(|event| event.kind == kind)
        {
            bucket.count = bucket.count.saturating_add(1);
            bucket.last_ms = bucket.last_ms.max(at_ms);
            return;
        }
        if events.len() >= MAX_ACTIVITIES {
            events.pop_front();
        }
        events.push_back(HumanActivity {
            kind,
            at_ms,
            last_ms: at_ms,
            count: 1,
        });
    }

    pub fn human_since(&self, tab_id: &str, since_ms: u64) -> Vec<HumanActivity> {
        self.lock()
            .human
            .get(tab_id)
            .into_iter()
            .flatten()
            .copied()
            .filter(|event| event.last_ms >= since_ms)
            .collect()
    }

    pub(super) fn forget_tab(&self, tab_id: &str) {
        let mut state = self.lock();
        state.batches.remove(tab_id);
        state.human.remove(tab_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_is_bounded_per_tab_and_close_releases_it() {
        let journal = ActivityJournal::default();
        journal.record_human("quiet", HumanActivityKind::Navigate);
        journal.record_human_at("busy", HumanActivityKind::Pointer, 0);
        for second in 1..=MAX_ACTIVITIES as u64 {
            journal.record_human_at("busy", HumanActivityKind::Key, second * BUCKET_MS);
        }
        let busy = journal.human_since("busy", 0);
        assert_eq!(busy.len(), MAX_ACTIVITIES);
        assert!(busy
            .iter()
            .all(|event| event.kind == HumanActivityKind::Key));
        let quiet = journal.human_since("quiet", 0);
        assert_eq!(quiet.len(), 1, "another tab must not evict quiet activity");
        assert_eq!(quiet[0].kind, HumanActivityKind::Navigate);
        journal.forget_tab("quiet");
        assert!(journal.human_since("quiet", 0).is_empty());
    }

    #[test]
    fn overlapping_batches_keep_the_tab_active_until_the_last_one_ends() {
        let journal = ActivityJournal::default();
        journal.start_agent("tab", "older");
        journal.start_agent("tab", "newer");
        journal.end_agent("tab", "newer");
        assert!(
            journal.agent_active("tab"),
            "the older batch still runs on the tab"
        );
        journal.end_agent("tab", "older");
        assert!(!journal.agent_active("tab"));
    }

    #[test]
    fn repeated_same_kind_records_within_a_second_share_one_entry() {
        let journal = ActivityJournal::default();
        for kind in [
            HumanActivityKind::Key,
            HumanActivityKind::Key,
            HumanActivityKind::Pointer,
            HumanActivityKind::Key,
        ] {
            journal.record_human("tab", kind);
        }
        assert_eq!(
            journal
                .human_since("tab", 0)
                .iter()
                .map(|event| event.kind)
                .collect::<Vec<_>>(),
            [HumanActivityKind::Key, HumanActivityKind::Pointer]
        );
    }

    #[test]
    fn a_bucket_counts_its_records_and_the_next_second_starts_a_new_entry() {
        let journal = ActivityJournal::default();
        for at_ms in [1_000, 1_400, 1_999, 2_000] {
            journal.record_human_at("tab", HumanActivityKind::Pointer, at_ms);
        }
        assert_eq!(
            journal
                .human_since("tab", 0)
                .iter()
                .map(|event| (event.at_ms, event.last_ms, event.count))
                .collect::<Vec<_>>(),
            [(1_000, 1_999, 3), (2_000, 2_000, 1)]
        );
        assert_eq!(
            journal.human_since("tab", 1_500).len(),
            2,
            "a bucket that ends inside the window still counts"
        );
        assert!(journal.human_since("tab", 2_001).is_empty());
    }

    #[test]
    fn only_pointer_input_that_presses_or_drags_counts_as_activity() {
        assert!(is_hover_only([true, true]));
        assert!(!is_hover_only([true, false]));
        assert!(!is_hover_only(std::iter::empty::<bool>()));
    }

    #[test]
    fn journal_recovers_after_poison_and_late_batch_end_preserves_new_batch() {
        let journal = ActivityJournal::default();
        let poisoned = std::panic::catch_unwind(|| {
            let _lock = journal.0.lock().unwrap();
            panic!("test poison");
        });
        assert!(poisoned.is_err());
        journal.start_agent("tab", "old");
        journal.start_agent("tab", "new");
        journal.end_agent("tab", "old");
        assert!(journal.agent_active("tab"));
        journal.end_agent("tab", "new");
        assert!(!journal.agent_active("tab"));
    }
}
