use super::*;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, Weak};
use tokio::time::Instant as Clock;

const RESIZE_ONLY_GRACE: Duration = Duration::from_secs(10);
const RECONNECT_GRACE: Duration = Duration::from_secs(2);
pub(super) const OWNED_BY_ANOTHER: &str = "pane_owned_by_another_viewer";

#[derive(Clone, Eq, Hash, PartialEq)]
pub(super) struct TabKey {
    runtime_id: String,
    tab_id: String,
}

impl TabKey {
    pub(super) fn new(runtime_id: &str, tab_id: &str) -> Self {
        Self {
            runtime_id: runtime_id.into(),
            tab_id: tab_id.into(),
        }
    }

    pub(super) fn tab_id(&self) -> &str {
        &self.tab_id
    }
}

pub(super) fn validate(id: &str) -> Result<(), ScratchError> {
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(unprocessable(
            "viewer_id must contain 1 to 64 ASCII letters, digits, underscores, or hyphens".into(),
        ));
    }
    Ok(())
}

#[derive(Default)]
struct Viewer {
    first_seen: u64,
    interaction: Option<u64>,
    expires: Option<Clock>,
    released: bool,
    size: Option<PaneMetrics>,
}

/// A viewer's standing on a tab: whether it owns the pane, and the tab's owner epoch, which grows
/// by one with every change of owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Ownership {
    pub(super) owner: bool,
    pub(super) epoch: u64,
}

#[derive(Default)]
struct TabViewers {
    viewers: HashMap<String, Viewer>,
    owner: Option<String>,
    pending: Option<PaneMetrics>,
    order: u64,
    epoch: u64,
    interest: bool,
    changed: bool,
    expiry: Option<Clock>,
    pane_writes: usize,
    #[cfg(test)]
    elections: usize,
}

impl TabViewers {
    fn prune(&mut self, now: Clock) {
        self.viewers
            .retain(|_, viewer| viewer.expires.is_none_or(|expires| now < expires));
    }

    /// A viewer seen while its tab's frames have bus interest stays live while that interest
    /// lasts; one seen without it stays live for the resize-only grace.
    fn see(&mut self, id: &str, now: Clock) -> &mut Viewer {
        self.order += 1;
        self.changed = true;
        let viewer = self.viewers.entry(id.into()).or_insert_with(|| Viewer {
            first_seen: self.order,
            ..Viewer::default()
        });
        viewer.released = false;
        viewer.expires = (!self.interest).then(|| now + RESIZE_ONLY_GRACE);
        viewer
    }

    /// The owner is elected again only after a viewer changed or the earliest grace period
    /// ended, and never while a pane write is in flight: that write belongs to the owner it was
    /// checked against.
    fn elect(&mut self, now: Clock) -> bool {
        if self.pane_writes > 0 || (!self.changed && self.expiry.is_none_or(|expiry| now < expiry))
        {
            return false;
        }
        self.prune(now);
        self.changed = false;
        self.expiry = self
            .viewers
            .values()
            .filter_map(|viewer| viewer.expires)
            .min();
        #[cfg(test)]
        {
            self.elections += 1;
        }
        let owner = self
            .viewers
            .iter()
            .max_by_key(|(_, v)| (v.interaction, v.first_seen));
        if owner.map(|(id, _)| id) == self.owner.as_ref() {
            return false;
        }
        self.pending = owner.and_then(|(_, v)| v.size);
        self.owner = owner.map(|(id, _)| id.clone());
        self.epoch += 1;
        true
    }

    fn ownership(&self, id: &str) -> Ownership {
        Ownership {
            owner: self.owner.as_deref() == Some(id),
            epoch: self.epoch,
        }
    }

    fn resize(&mut self, id: &str, size: PaneMetrics, claim: bool, now: Clock) -> (bool, bool) {
        self.prune(now);
        let viewer = self.see(id, now);
        viewer.size = Some(size);
        if claim {
            self.viewers.get_mut(id).unwrap().interaction = Some(self.order);
        }
        let changed = self.elect(now);
        let owner = self.owner.as_deref() == Some(id);
        if owner && self.pending.is_some() {
            self.pending = Some(size);
        }
        (owner, changed)
    }

    fn input(&mut self, id: &str, now: Clock) -> bool {
        self.prune(now);
        if self.viewers.contains_key(id) {
            self.see(id, now);
            let order = self.order;
            self.viewers.get_mut(id).unwrap().interaction = Some(order);
        }
        self.elect(now)
    }

    /// The bus does not name the viewers that subscribed to a tab's frames: every viewer known
    /// to a tab with interest is live, and when the interest ends they all expire after the
    /// reconnect grace unless it resumes first.
    fn set_interest(&mut self, interest: bool, now: Clock) {
        if self.interest == interest {
            return;
        }
        if interest {
            self.prune(now);
        }
        self.interest = interest;
        self.changed = true;
        for viewer in self.viewers.values_mut() {
            if interest && !viewer.released {
                viewer.expires = None;
            } else if !interest && viewer.expires.is_none() {
                viewer.expires = Some(now + RECONNECT_GRACE);
            }
        }
    }

    fn release(&mut self, id: &str, now: Clock) -> bool {
        let Some(viewer) = self.viewers.get_mut(id) else {
            return false;
        };
        let grace = now + RECONNECT_GRACE;
        viewer.released = true;
        viewer.expires = Some(viewer.expires.map_or(grace, |expires| expires.min(grace)));
        self.changed = true;
        true
    }
}

struct TabEntry<T> {
    tab: Weak<T>,
    state: TabViewers,
}

/// Viewer state per logical tab, keyed by runtime and tab id. A tab's viewers live as long as
/// its transport wrapper does; its owner epoch belongs to the tab itself, so a reconnect that
/// replaces the wrapper continues it. An epoch leaves with its tab; one that had to be dropped
/// for space resumes above every epoch handed out before.
struct Registry<T> {
    entries: HashMap<TabKey, TabEntry<T>>,
    epochs: HashMap<TabKey, u64>,
    high_water: u64,
    inventories: HashMap<String, usize>,
    interest: HashMap<String, usize>,
}

const MAX_EPOCHS: usize = 4096;

impl<T> Default for Registry<T> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            epochs: HashMap::new(),
            high_water: 0,
            inventories: HashMap::new(),
            interest: HashMap::new(),
        }
    }
}

impl<T> Registry<T> {
    fn with<R>(&mut self, key: &TabKey, tab: &Arc<T>, f: impl FnOnce(&mut TabViewers) -> R) -> R {
        let weak = Arc::downgrade(tab);
        if !self
            .entries
            .get(key)
            .is_some_and(|entry| entry.tab.ptr_eq(&weak))
        {
            self.entries.retain(|_, entry| entry.tab.strong_count() > 0);
            let epoch = self.epochs.get(key).copied().unwrap_or(self.high_water);
            self.entries.insert(
                key.clone(),
                TabEntry {
                    tab: weak,
                    state: TabViewers {
                        epoch,
                        interest: self.interest.contains_key(&key.tab_id),
                        ..TabViewers::default()
                    },
                },
            );
        }
        let state = &mut self.entries.get_mut(key).unwrap().state;
        let result = f(state);
        let epoch = state.epoch;
        self.keep_epoch(key, epoch);
        result
    }

    fn existing<R>(
        &mut self,
        key: &TabKey,
        tab: &Weak<T>,
        f: impl FnOnce(&mut TabViewers) -> R,
    ) -> Option<R> {
        let entry = self
            .entries
            .get_mut(key)
            .filter(|entry| entry.tab.ptr_eq(tab))?;
        let result = f(&mut entry.state);
        let epoch = entry.state.epoch;
        self.keep_epoch(key, epoch);
        Some(result)
    }

    fn keep_epoch(&mut self, key: &TabKey, epoch: u64) {
        self.high_water = self.high_water.max(epoch);
        if self.epochs.get(key) == Some(&epoch) {
            return;
        }
        if !self.epochs.contains_key(key) && self.epochs.len() >= MAX_EPOCHS {
            let lowest = self
                .epochs
                .iter()
                .min_by_key(|(_, epoch)| **epoch)
                .map(|(key, _)| key.clone());
            if let Some(lowest) = lowest {
                self.epochs.remove(&lowest);
            }
        }
        self.epochs.insert(key.clone(), epoch);
    }

    /// Counts the frame producers of `tab_id`, and moves its viewers' liveness with the first
    /// one that starts and the last one that ends.
    fn set_interest(
        &mut self,
        tab_id: &str,
        interest: bool,
        now: Clock,
    ) -> Vec<(TabKey, Weak<T>, Vec<String>)> {
        let count = self.interest.entry(tab_id.into()).or_default();
        if interest {
            *count += 1;
            if *count > 1 {
                return Vec::new();
            }
        } else {
            *count = count.saturating_sub(1);
            if *count > 0 {
                return Vec::new();
            }
            self.interest.remove(tab_id);
        }
        let mut ended = Vec::new();
        for (key, entry) in &mut self.entries {
            if key.tab_id == tab_id {
                entry.state.set_interest(interest, now);
                if !interest {
                    ended.push((
                        key.clone(),
                        entry.tab.clone(),
                        entry.state.viewers.keys().cloned().collect(),
                    ));
                }
            }
        }
        ended
    }

    fn stamp(&mut self, key: &TabKey, now: Clock) -> ((Option<String>, Option<u64>), bool) {
        let Some(entry) = self
            .entries
            .get_mut(key)
            .filter(|entry| entry.tab.strong_count() > 0)
        else {
            return ((None, None), false);
        };
        let changed = entry.state.elect(now);
        (
            (entry.state.owner.clone(), Some(entry.state.epoch)),
            changed,
        )
    }

    /// Whether the number of open tabs of `runtime_id` changed since it was last looked at: only
    /// then can a tab have closed.
    fn inventory_changed(&mut self, runtime_id: &str, open: usize) -> bool {
        self.inventories.insert(runtime_id.into(), open) != Some(open)
    }

    /// Forgets the tabs of `runtime_id` that are no longer open.
    fn forget_missing(&mut self, runtime_id: &str, open: &HashSet<String>) {
        let gone = |key: &TabKey| key.runtime_id == runtime_id && !open.contains(&key.tab_id);
        self.epochs.retain(|key, _| !gone(key));
        self.entries.retain(|key, _| !gone(key));
    }
}

static VIEWERS: std::sync::LazyLock<Mutex<Registry<headless_chrome::Tab>>> =
    std::sync::LazyLock::new(|| Mutex::new(Registry::default()));

fn registry() -> MutexGuard<'static, Registry<headless_chrome::Tab>> {
    VIEWERS.lock().unwrap_or_else(|e| e.into_inner())
}

fn with_tab<T>(
    key: &TabKey,
    tab: &Arc<headless_chrome::Tab>,
    f: impl FnOnce(&mut TabViewers) -> T,
) -> T {
    registry().with(key, tab, f)
}

/// Records a viewer's desired size; a claim also makes it the most recent interaction. A claim
/// must only be made while holding the tab gate the pane is written under.
pub(super) fn resize(
    key: &TabKey,
    tab: &Arc<headless_chrome::Tab>,
    id: &str,
    size: PaneMetrics,
    claim: bool,
) -> Ownership {
    let (ownership, changed) = with_tab(key, tab, |state| {
        let (_, changed) = state.resize(id, size, claim, Clock::now());
        (state.ownership(id), changed)
    });
    if changed {
        frames::refresh_owner(key);
    }
    ownership
}

/// Makes an accepted input the viewer's most recent interaction; called while the input still
/// holds the tab gate, so the election is ordered with pane writes.
pub(super) fn input(key: &TabKey, tab: &Arc<headless_chrome::Tab>, id: &str) {
    if with_tab(key, tab, |state| state.input(id, Clock::now())) {
        frames::refresh_owner(key);
    }
}

pub(super) fn owns(key: &TabKey, tab: &Arc<headless_chrome::Tab>, id: &str) -> Ownership {
    let (ownership, changed) = with_tab(key, tab, |state| {
        let changed = state.elect(Clock::now());
        (state.ownership(id), changed)
    });
    if changed {
        frames::refresh_owner(key);
    }
    ownership
}

pub(super) fn sync(key: &TabKey, rt: &mut BrowserRuntime, tab: &Arc<headless_chrome::Tab>) {
    drop(sync_for_write(key, rt, tab));
}

/// Moves the owner's desired size into the runtime's pane sizes, and keeps that owner until the
/// returned fence is dropped, so a pane write made under the fence cannot follow the election
/// of another viewer.
pub(super) fn sync_for_write(
    key: &TabKey,
    rt: &mut BrowserRuntime,
    tab: &Arc<headless_chrome::Tab>,
) -> PaneWriteFence {
    let (desired, epoch, changed) = with_tab(key, tab, |state| {
        let changed = state.elect(Clock::now());
        state.pane_writes += 1;
        (state.pending.take(), state.epoch, changed)
    });
    if let Some(size) = desired {
        rt.pane.remember(Some(tab.get_target_id()), size);
    }
    if changed {
        frames::refresh_owner(key);
    }
    let open = rt.browser.get_tabs().lock().map(|tabs| tabs.len());
    if let Ok(open) = open {
        if registry().inventory_changed(&key.runtime_id, open) {
            let live = rt.browser.get_tabs().lock().map(|tabs| {
                tabs.iter()
                    .map(|tab| tab.get_target_id().clone())
                    .collect::<HashSet<_>>()
            });
            if let Ok(live) = live {
                registry().forget_missing(&key.runtime_id, &live);
            }
        }
    }
    PaneWriteFence::new(key, tab, epoch)
}

/// Fences a pane write for `viewer`, or for a legacy request without one; the viewer's standing
/// when it no longer owns the pane.
pub(super) fn fence_pane_write(
    key: &TabKey,
    tab: &Arc<headless_chrome::Tab>,
    viewer: Option<&str>,
) -> Result<PaneWriteFence, Ownership> {
    let (fenced, changed) = with_tab(key, tab, |state| {
        let changed = state.elect(Clock::now());
        let ownership = state.ownership(viewer.unwrap_or_default());
        let fenced = if viewer.is_none() || ownership.owner {
            state.pane_writes += 1;
            Ok(ownership.epoch)
        } else {
            Err(ownership)
        };
        (fenced, changed)
    });
    if changed {
        frames::refresh_owner(key);
    }
    fenced.map(|epoch| PaneWriteFence::new(key, tab, epoch))
}

pub(super) struct PaneWriteFence {
    key: TabKey,
    tab: Weak<headless_chrome::Tab>,
    epoch: u64,
}

impl PaneWriteFence {
    fn new(key: &TabKey, tab: &Arc<headless_chrome::Tab>, epoch: u64) -> Self {
        Self {
            key: key.clone(),
            tab: Arc::downgrade(tab),
            epoch,
        }
    }

    pub(super) fn epoch(&self) -> u64 {
        self.epoch
    }
}

impl Drop for PaneWriteFence {
    fn drop(&mut self) {
        let changed = registry()
            .existing(&self.key, &self.tab, |state| {
                state.pane_writes = state.pane_writes.saturating_sub(1);
                state.elect(Clock::now())
            })
            .unwrap_or(false);
        if changed {
            frames::refresh_owner(&self.key);
        }
    }
}

pub(super) fn discard_pending(key: &TabKey, tab: &Arc<headless_chrome::Tab>) {
    with_tab(key, tab, |state| {
        state.pending = None;
    });
}

/// Starts or ends one frame producer's bus interest in `tab_id`. When the last one ends, the
/// tab's viewers start their reconnect grace and their pointer drags are released.
pub(super) fn set_interest(tab_id: &str, interest: bool) {
    let ended = registry().set_interest(tab_id, interest, Clock::now());
    for (key, tab, viewers) in ended {
        if let Some(tab) = tab.upgrade() {
            for viewer in viewers {
                super::pointer_viewer_disconnected(&key, &tab, &viewer);
            }
        }
    }
}

pub(super) fn release(key: &TabKey, viewer: &str) {
    let released = {
        let mut registry = registry();
        registry.entries.get_mut(key).and_then(|entry| {
            entry
                .state
                .release(viewer, Clock::now())
                .then(|| entry.tab.clone())
        })
    };
    if let Some(tab) = released.and_then(|tab| tab.upgrade()) {
        super::pointer_viewer_disconnected(key, &tab, viewer);
        frames::refresh_owner(key);
    }
}

/// The viewer owning the tab's pane and the tab's owner epoch, for a frame published now; no
/// epoch for a tab without a viewer entry.
pub(super) fn stamp(key: &TabKey) -> (Option<String>, Option<u64>) {
    let (stamp, changed) = registry().stamp(key, Clock::now());
    if changed {
        frames::refresh_owner(key);
    }
    stamp
}

/// When the next viewer of the tab expires, so its owner is elected again without a request.
pub(super) fn next_expiry(key: &TabKey) -> Option<Clock> {
    registry()
        .entries
        .get(key)
        .and_then(|entry| entry.state.viewers.values().filter_map(|v| v.expires).min())
}

#[cfg(test)]
mod tests {
    use super::*;

    impl TabViewers {
        /// A viewer that has the tab's frames: its tab has bus interest and it was seen.
        fn subscribe(&mut self, id: &str, now: Clock) -> bool {
            self.set_interest(true, now);
            self.prune(now);
            self.see(id, now);
            self.elect(now)
        }

        fn disconnect(&mut self, id: &str, now: Clock) {
            self.release(id, now);
        }
    }

    #[test]
    fn viewers_live_with_the_tabs_frame_interest_and_resize_only_viewers_for_their_grace() {
        let mut state = TabViewers::default();
        let now = Clock::now();
        let at = |ms| now + Duration::from_millis(ms);
        let a = validate_pane(600, 400, None).unwrap();
        let b = validate_pane(700, 500, None).unwrap();
        assert_eq!(state.resize("a", a, false, now), (true, true));
        assert!(!state.elect(at(9_999)));
        assert!(
            state.elect(at(10_000)),
            "a viewer seen without frame interest leaves after the resize-only grace"
        );
        assert_eq!(state.owner, None);

        state.set_interest(true, at(10_000));
        assert_eq!(state.resize("a", a, true, at(10_000)), (true, true));
        assert!(
            !state.elect(at(60_000)),
            "a viewer stays while the tab's frames have interest"
        );
        state.set_interest(false, at(60_000));
        assert!(!state.elect(at(61_000)));
        state.set_interest(true, at(61_000));
        assert!(
            !state.elect(at(62_000)),
            "interest resumed within the reconnect grace keeps the owner"
        );
        assert!(state.ownership("a").owner);
        state.set_interest(false, at(70_000));
        assert!(!state.elect(at(71_999)));
        assert!(
            state.elect(at(72_000)),
            "every viewer expires a reconnect grace after the interest ends"
        );
        assert_eq!(state.owner, None);

        state.set_interest(true, at(80_000));
        assert_eq!(state.resize("a", a, true, at(80_000)), (true, true));
        assert_eq!(state.resize("b", b, false, at(80_001)), (false, false));
        assert!(!state.release("c", at(81_000)), "an unknown viewer");
        assert!(state.release("a", at(81_000)));
        assert!(!state.elect(at(82_999)));
        assert!(
            state.elect(at(83_000)),
            "a released viewer leaves after the grace"
        );
        assert!(state.ownership("b").owner);
        assert_eq!(state.pending, Some(b), "the new owner's size is applied");
        assert!(!state.input("b", at(83_000)));
        assert_eq!(state.resize("a", a, false, at(83_001)), (false, false));
        assert!(
            state.viewers["a"].expires.is_none(),
            "a released viewer that is seen again is live again"
        );
    }

    #[test]
    fn frames_are_stamped_with_the_elected_owner_and_epoch_of_a_live_tab_entry_only() {
        let mut registry = Registry::<u8>::default();
        let now = Clock::now();
        let key = TabKey::new("runtime", "x");
        assert_eq!(registry.stamp(&key, now), ((None, None), false));
        let tab = Arc::new(0u8);
        let size = validate_pane(600, 400, None).unwrap();
        registry.with(&key, &tab, |state| state.see("a", now).size = Some(size));
        assert_eq!(
            registry.stamp(&key, now),
            ((Some("a".into()), Some(1)), true),
            "stamping elects a changed owner"
        );
        assert_eq!(
            registry.stamp(&key, now),
            ((Some("a".into()), Some(1)), false)
        );
        assert_eq!(
            registry.stamp(&key, now + RESIZE_ONLY_GRACE),
            ((None, Some(2)), true),
            "an expired owner leaves the tab without one, under a new epoch"
        );
        drop(tab);
        assert_eq!(registry.stamp(&key, now), ((None, None), false));
    }

    #[test]
    fn a_tab_entry_follows_the_interest_of_its_last_frame_producer() {
        let mut registry = Registry::<u8>::default();
        let now = Clock::now();
        let key = TabKey::new("runtime", "x");
        let tab = Arc::new(0u8);
        let size = validate_pane(600, 400, None).unwrap();
        assert!(registry.set_interest("x", true, now).is_empty());
        assert!(registry.set_interest("x", true, now).is_empty());
        registry.with(&key, &tab, |state| state.resize("a", size, false, now));
        let expires = |registry: &mut Registry<u8>| {
            registry.with(&key, &tab, |state| state.viewers["a"].expires)
        };
        assert_eq!(
            expires(&mut registry),
            None,
            "created while frames had interest"
        );
        assert!(
            registry.set_interest("x", false, now).is_empty(),
            "another producer still has interest"
        );
        assert_eq!(expires(&mut registry), None);
        let ended = registry.set_interest("x", false, now);
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].2, vec!["a".to_string()]);
        assert_eq!(expires(&mut registry), Some(now + RECONNECT_GRACE));
        assert!(registry.set_interest("y", false, now).is_empty());
    }

    #[test]
    fn owner_epoch_survives_a_same_runtime_reconnect_when_another_tab_is_seen_first() {
        let mut registry = Registry::<u8>::default();
        let now = Clock::now();
        let (x, y) = (TabKey::new("runtime", "x"), TabKey::new("runtime", "y"));
        let size = validate_pane(600, 400, None).unwrap();
        let first = Arc::new(0u8);
        for viewer in ["a", "b", "c"] {
            registry.with(&x, &first, |state| state.resize(viewer, size, true, now));
        }
        let observed = registry.with(&x, &first, |state| state.epoch);
        assert_eq!(observed, 3);
        drop(first);
        let other = Arc::new(1u8);
        registry.with(&y, &other, |state| state.subscribe("d", now));
        let reconnected = Arc::new(0u8);
        let resumed = registry.with(&x, &reconnected, |state| state.epoch);
        assert!(
            resumed >= observed,
            "tab x went back from epoch {observed} to {resumed}"
        );
        registry.with(&x, &reconnected, |state| state.resize("a", size, true, now));
        assert_eq!(
            registry.with(&x, &reconnected, |state| state.epoch),
            observed + 1
        );
    }

    #[test]
    fn a_closed_tab_leaves_the_registry_and_any_new_epoch_starts_above_every_earlier_one() {
        let mut registry = Registry::<u8>::default();
        let now = Clock::now();
        let size = validate_pane(600, 400, None).unwrap();
        let (x, y) = (TabKey::new("runtime", "x"), TabKey::new("runtime", "y"));
        let (tab_x, tab_y) = (Arc::new(0u8), Arc::new(1u8));
        for viewer in ["a", "b", "c", "d"] {
            registry.with(&x, &tab_x, |state| state.resize(viewer, size, true, now));
        }
        let tab_x_epoch = registry.with(&x, &tab_x, |state| state.epoch);
        assert_eq!(tab_x_epoch, 4);
        registry.with(&y, &tab_y, |state| state.subscribe("e", now));
        let tab_y_epoch = registry.with(&y, &tab_y, |state| state.epoch);
        assert_eq!(
            tab_y_epoch,
            tab_x_epoch + 1,
            "a tab seen for the first time continues above earlier epochs"
        );
        let other = TabKey::new("other", "x");
        registry.with(&other, &tab_x, |state| state.subscribe("f", now));
        registry.forget_missing("runtime", &HashSet::from(["y".to_string()]));
        assert!(!registry.epochs.contains_key(&x));
        assert!(registry.epochs.contains_key(&y));
        assert!(
            registry.epochs.contains_key(&other),
            "another runtime's tab with the same id"
        );
        assert!(registry
            .existing(&x, &Arc::downgrade(&tab_x), |_| ())
            .is_none());
        registry.epochs.clear();
        let z = TabKey::new("runtime", "z");
        let tab_z = Arc::new(2u8);
        assert_eq!(
            registry.with(&z, &tab_z, |state| state.epoch),
            tab_y_epoch + 1,
            "an evicted or new tab never starts below an epoch already handed out"
        );
    }

    #[test]
    fn closed_tabs_are_looked_for_only_when_a_runtime_tab_count_changes() {
        let mut registry = Registry::<u8>::default();
        assert!(registry.inventory_changed("runtime", 2));
        for _ in 0..100 {
            assert!(
                !registry.inventory_changed("runtime", 2),
                "a steady inventory is not scanned again"
            );
        }
        assert!(registry.inventory_changed("runtime", 1));
        assert!(!registry.inventory_changed("runtime", 1));
        assert!(
            registry.inventory_changed("other", 1),
            "counted per runtime"
        );
    }

    #[test]
    fn steady_frames_reuse_the_cached_owner_until_a_viewer_changes_or_a_grace_ends() {
        let mut state = TabViewers::default();
        let now = Clock::now();
        let at = |ms| now + Duration::from_millis(ms);
        assert!(state.subscribe("a", now));
        assert!(state.subscribe("b", now));
        assert!(state.input("a", now));
        state.disconnect("b", now);
        assert!(!state.elect(now));
        let elections = state.elections;
        for ms in 0..2_000 {
            assert!(!state.elect(at(ms)));
            assert!(state.ownership("a").owner);
        }
        assert_eq!(
            state.elections, elections,
            "nothing changed and no grace ended: no viewer is rescanned"
        );
        assert!(
            !state.elect(at(2_000)),
            "b's reconnect grace ended; a still owns"
        );
        assert_eq!(state.elections, elections + 1);
        assert!(!state.viewers.contains_key("b"));
        assert!(!state.elect(at(60_000)));
        assert_eq!(
            state.elections,
            elections + 1,
            "no grace is pending any more"
        );
        let size = validate_pane(600, 400, None).unwrap();
        assert_eq!(state.resize("c", size, false, at(60_000)), (false, false));
        assert_eq!(
            state.elections,
            elections + 2,
            "a changed viewer is elected again"
        );
    }

    #[test]
    fn owner_epoch_grows_with_every_change_of_owner_and_only_then() {
        let mut state = TabViewers::default();
        let now = Clock::now();
        let at = |ms| now + Duration::from_millis(ms);
        let a = validate_pane(600, 400, None).unwrap();
        let b = validate_pane(700, 500, None).unwrap();
        assert_eq!(
            state.ownership("a"),
            Ownership {
                owner: false,
                epoch: 0
            }
        );
        assert!(state.subscribe("a", now));
        assert_eq!(
            state.ownership("a"),
            Ownership {
                owner: true,
                epoch: 1
            }
        );
        assert!(!state.input("a", now));
        assert_eq!(state.resize("b", b, false, now), (false, false));
        assert!(!state.elect(at(1)));
        assert_eq!(
            state.epoch, 1,
            "an interaction or resize that keeps the owner"
        );

        assert_eq!(state.resize("b", b, true, at(100)), (true, true));
        assert_eq!(
            state.ownership("b"),
            Ownership {
                owner: true,
                epoch: 2
            },
            "claim"
        );
        assert_eq!(
            state.ownership("a"),
            Ownership {
                owner: false,
                epoch: 2
            }
        );
        assert_eq!(state.resize("a", a, false, at(200)), (false, false));
        assert!(!state.subscribe("c", at(300)));
        assert_eq!(state.epoch, 2, "a non-owner's resize or a new viewer");

        assert!(state.release("b", at(8_100)));
        assert!(!state.elect(at(10_099)));
        assert!(state.elect(at(10_100)), "b released; its grace ended");
        assert_eq!(
            state.ownership("a"),
            Ownership {
                owner: true,
                epoch: 3
            },
            "owner expiry"
        );
        assert_eq!(state.pending, Some(a));

        state.disconnect("a", at(10_200));
        assert!(!state.elect(at(12_199)));
        assert_eq!(state.epoch, 3);
        assert!(state.elect(at(12_200)));
        assert_eq!(
            state.ownership("c"),
            Ownership {
                owner: true,
                epoch: 4
            },
            "owner departure"
        );
        for ms in [12_201, 20_000, 60_000] {
            assert!(!state.elect(at(ms)));
        }
        assert_eq!(state.epoch, 4);
    }

    #[test]
    fn a_pane_write_keeps_its_owner_until_the_write_ends() {
        let mut state = TabViewers::default();
        let now = Clock::now();
        let a = validate_pane(600, 400, None).unwrap();
        let b = validate_pane(700, 500, None).unwrap();
        assert_eq!(state.resize("a", a, false, now), (true, true));
        state.pending = None;
        let epoch = state.epoch;
        state.pane_writes += 1;
        assert!(
            !state.subscribe("b", now),
            "a newer viewer is not elected while a's size is being written"
        );
        assert_eq!(state.resize("b", b, false, now), (false, false));
        assert!(!state.elect(now + RESIZE_ONLY_GRACE));
        assert_eq!(
            state.ownership("a"),
            Ownership {
                owner: true,
                epoch
            }
        );
        assert_eq!(state.pending, None);
        state.pane_writes -= 1;
        assert!(state.elect(now + RESIZE_ONLY_GRACE));
        assert_eq!(
            state.ownership("b"),
            Ownership {
                owner: true,
                epoch: epoch + 1
            }
        );
        assert_eq!(
            state.pending,
            Some(b),
            "the new owner's size follows the write"
        );
    }

    #[test]
    fn owner_follows_interaction_then_first_seen_and_applies_saved_size() {
        let mut state = TabViewers::default();
        let a = validate_pane(600, 400, None).unwrap();
        let b = validate_pane(700, 500, None).unwrap();
        let now = Clock::now();
        assert_eq!(state.resize("a", a, false, now), (true, true));
        assert!(state.subscribe("b", now));
        assert_eq!(state.owner.as_deref(), Some("b"));
        assert_eq!(state.resize("a", a, false, now), (false, false));
        assert_eq!(state.pending, None);
        assert!(state.input("a", now));
        assert_eq!(state.pending.take(), Some(a));
        assert!(
            !state.subscribe("c", now),
            "a later, noninteracting viewer cannot steal ownership"
        );
        assert_eq!(state.resize("b", b, true, now), (true, true));
        assert_eq!(state.pending.take(), Some(b));
        state.disconnect("b", now);
        assert!(!state.elect(now + RECONNECT_GRACE - Duration::from_millis(1)));
        assert!(state.elect(now + RECONNECT_GRACE));
        assert_eq!(state.owner.as_deref(), Some("a"));
        assert_eq!(state.pending.take(), Some(a));
        state.disconnect("a", now + RECONNECT_GRACE);
        assert!(state.elect(now + RECONNECT_GRACE * 2));
        assert_eq!(state.owner.as_deref(), Some("c"));
    }

    #[test]
    fn resumed_interest_does_not_revive_a_viewer_whose_grace_already_ended() {
        let mut state = TabViewers::default();
        let now = Clock::now();
        let at = |ms| now + Duration::from_millis(ms);
        let a = validate_pane(600, 400, None).unwrap();
        let b = validate_pane(700, 500, None).unwrap();
        state.set_interest(true, now);
        assert_eq!(state.resize("a", a, true, now), (true, true));
        state.set_interest(false, at(1_000));
        assert_eq!(
            state.resize("b", b, false, at(2_000)),
            (false, false),
            "a still owns inside its reconnect grace"
        );
        state.set_interest(true, at(5_000));
        assert!(
            !state.viewers.contains_key("a"),
            "a's reconnect grace ended before the interest resumed"
        );
        assert!(state.viewers["b"].expires.is_none());
        let epoch = state.epoch;
        assert!(state.elect(at(5_000)));
        assert_eq!(
            state.ownership("b"),
            Ownership {
                owner: true,
                epoch: epoch + 1
            }
        );
        assert_eq!(state.pending, Some(b));
        assert!(!state.elect(at(60_000)), "b stays live with the interest");
    }

    #[test]
    fn a_released_viewer_that_interacts_or_resizes_again_is_a_live_viewer_again() {
        let mut state = TabViewers::default();
        let now = Clock::now();
        let at = |ms| now + Duration::from_millis(ms);
        let a = validate_pane(600, 400, None).unwrap();
        let b = validate_pane(700, 500, None).unwrap();
        state.set_interest(true, now);
        assert_eq!(state.resize("a", a, true, now), (true, true));
        assert_eq!(state.resize("b", b, false, at(1)), (false, false));

        assert!(state.release("a", at(100)));
        assert!(!state.input("a", at(1_000)), "a still owns");
        assert!(
            state.viewers["a"].expires.is_none() && !state.viewers["a"].released,
            "an input after a release makes the viewer live again"
        );
        assert!(!state.elect(at(60_000)));
        assert!(state.ownership("a").owner);

        assert!(state.release("a", at(60_000)));
        assert!(state.elect(at(62_000)), "a's grace after its release ended");
        assert!(state.ownership("b").owner);
        let epoch = state.epoch;
        assert_eq!(
            state.resize("a", a, false, at(70_000)),
            (true, true),
            "a re-announced viewer is the newest noninteracting one"
        );
        assert_eq!(state.epoch, epoch + 1);
        assert!(state.viewers["a"].expires.is_none());
        assert!(state.input("b", at(70_001)), "an interaction wins it back");
        assert!(state.ownership("b").owner);
        assert!(
            !state.elect(at(200_000)),
            "both stay live with the interest"
        );
        assert!(state.viewers.contains_key("a"));

        state.set_interest(false, at(200_000));
        assert!(state.release("b", at(200_000)));
        assert!(
            state.elect(at(202_000)),
            "every viewer left with the interest"
        );
        assert_eq!(state.owner, None);
        assert_eq!(state.resize("b", b, true, at(203_000)), (true, true));
        assert_eq!(
            state.viewers["b"].expires,
            Some(at(203_000) + RESIZE_ONLY_GRACE),
            "a viewer back without frame interest is live for the resize-only grace"
        );
    }

    #[test]
    fn a_poisoned_registry_lock_does_not_panic_its_users() {
        let poisoned = std::thread::spawn(|| {
            let _guard = registry();
            panic!("poison the viewers registry");
        })
        .join();
        assert!(poisoned.is_err());
        assert!(VIEWERS.is_poisoned());
        let key = TabKey::new("poisoned-runtime", "poisoned-tab");
        drop(PaneWriteFence {
            key: key.clone(),
            tab: Weak::new(),
            epoch: 0,
        });
        assert_eq!(stamp(&key), (None, None));
        assert_eq!(next_expiry(&key), None);
        release(&key, "viewer");
        set_interest("poisoned-tab", true);
        set_interest("poisoned-tab", false);
        VIEWERS.clear_poison();
    }
}
