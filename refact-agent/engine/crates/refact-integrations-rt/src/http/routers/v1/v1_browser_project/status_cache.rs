use super::*;
use std::collections::HashMap;
use std::sync::{Mutex, Weak};

type Viewport = (f64, f64);
const MAX_PROJECTS: usize = 128;

struct Snapshot {
    owner: Weak<refact_browser::RuntimeOwnership>,
    epoch: u64,
    captured_at: Instant,
    status: BrowserStatusPayload,
}

struct Measurement {
    tab: Weak<headless_chrome::Tab>,
    url: String,
    viewport: Viewport,
}

#[derive(Default)]
struct StatusCache {
    snapshots: HashMap<String, Snapshot>,
    viewports: HashMap<String, Measurement>,
}

static CACHE: std::sync::LazyLock<Mutex<StatusCache>> =
    std::sync::LazyLock::new(|| Mutex::new(StatusCache::default()));

pub(super) fn store(
    scope: &ProjectBrowserScope,
    ownership: &Arc<refact_browser::RuntimeOwnership>,
    epoch: u64,
    captured_at: Instant,
    status: &BrowserStatusPayload,
) {
    let mut cache = CACHE.lock().unwrap();
    if cache
        .snapshots
        .get(scope.project_id())
        .is_some_and(|old| old.captured_at > captured_at)
    {
        return;
    }
    if cache.snapshots.len() >= MAX_PROJECTS && !cache.snapshots.contains_key(scope.project_id()) {
        let oldest = cache
            .snapshots
            .iter()
            .min_by_key(|(_, record)| record.captured_at)
            .map(|(key, _)| key.clone());
        if let Some(oldest) = oldest {
            cache.snapshots.remove(&oldest);
        }
    }
    cache.snapshots.insert(
        scope.project_id().into(),
        Snapshot {
            owner: Arc::downgrade(ownership),
            epoch,
            captured_at,
            status: status.clone(),
        },
    );
}

fn is_matching_snapshot<T>(
    cached: &Arc<T>,
    expected: Option<&Arc<T>>,
    current_generation: bool,
    captured_epoch: u64,
    live_epoch: u64,
    attached_owner: Option<&str>,
    scope_owner: &str,
) -> bool {
    current_generation
        && captured_epoch == live_epoch
        && attached_owner == Some(scope_owner)
        && expected.is_none_or(|expected| Arc::ptr_eq(expected, cached))
}

/// The last complete snapshot of this project, marked busy, while it still describes the
/// project's current runtime generation, connection and owner; otherwise a bare busy status.
pub(super) fn busy_status(
    scope: &ProjectBrowserScope,
    owner: Option<&Arc<refact_browser::RuntimeOwnership>>,
    runtime_id: Option<&str>,
) -> BrowserStatusPayload {
    let scope_owner = scope.owner_id();
    let cache = CACHE.lock().unwrap();
    if let Some(entry) = cache.snapshots.get(scope.project_id()) {
        if let Some(cached_owner) = entry.owner.upgrade().filter(|cached| {
            is_matching_snapshot(
                cached,
                owner,
                cached.is_current_generation(),
                entry.epoch,
                cached.connection_epoch(),
                cached.attached_chat_id().as_deref(),
                &scope_owner,
            ) && runtime_id.is_none_or(|id| owner.is_some() && cached.runtime_id() == id)
        }) {
            return BrowserStatusPayload {
                busy: true,
                connected: cached_owner.is_connected(),
                ..entry.status.clone()
            };
        }
    }
    super::busy_status(
        scope,
        runtime_id,
        owner.is_some_and(|owner| owner.is_connected()),
    )
}

pub(super) fn set_viewport(tab: &Arc<headless_chrome::Tab>, url: &str, viewport: Viewport) {
    let mut cache = CACHE.lock().unwrap();
    if let Some(old) = cache.viewports.get_mut(tab.get_target_id()) {
        if old.tab.ptr_eq(&Arc::downgrade(tab)) && old.url == url && old.viewport == viewport {
            return;
        }
    } else {
        cache
            .viewports
            .retain(|_, measurement| measurement.tab.strong_count() > 0);
    }
    cache.viewports.insert(
        tab.get_target_id().clone(),
        Measurement {
            tab: Arc::downgrade(tab),
            url: url.into(),
            viewport,
        },
    );
}

pub(super) fn viewport(tab: &Arc<headless_chrome::Tab>, url: &str) -> Option<BrowserViewportSize> {
    let cache = CACHE.lock().unwrap();
    let entry = cache.viewports.get(tab.get_target_id())?;
    (entry.tab.ptr_eq(&Arc::downgrade(tab)) && entry.url == url).then_some(BrowserViewportSize {
        width: entry.viewport.0,
        height: entry.viewport.1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_rejects_replacement_retirement_reconnect_and_other_project() {
        let installed = Arc::new(1);
        let different_generation = Arc::new(1);
        let matches = |expected, current, epoch, owner| {
            is_matching_snapshot(&installed, expected, current, 5, epoch, owner, "project-a")
        };
        assert!(matches(Some(&installed), true, 5, Some("project-a")));
        assert!(
            matches(None, true, 5, Some("project-a")),
            "an unavailable registry need not erase a valid snapshot"
        );
        assert!(!matches(
            Some(&different_generation),
            true,
            5,
            Some("project-a")
        ));
        assert!(!matches(None, false, 5, Some("project-a")));
        assert!(!matches(Some(&installed), true, 6, Some("project-a")));
        assert!(!matches(Some(&installed), true, 5, Some("project-b")));
        assert!(!matches(Some(&installed), true, 5, None));
    }
}
