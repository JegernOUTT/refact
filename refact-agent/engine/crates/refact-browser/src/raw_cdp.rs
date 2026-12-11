//! Raw CDP commands bypass the typed emulation bookkeeping, so a recorded per-tab device stays
//! replayable on reconnect only while no raw command that could have reached its tab was sent
//! after the device was recorded. Read-only queries on an explicit allowlist are the only
//! exception.
//!
//! The record is process-wide and keyed by the browser endpoint, so a command sent by any
//! runtime attached to the same browser taints the tabs of every other runtime attached to it.
//! Clients outside this process cannot be observed.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

/// Protocol getters and capability queries: they read state and cannot change any tab's
/// emulation. Every other raw method, including target-message forwarding, taints.
const READ_ONLY_METHODS: &[&str] = &[
    "Browser.getVersion",
    "Emulation.canEmulate",
    "Emulation.getOverriddenSensorInformation",
    "Page.getFrameTree",
    "Page.getLayoutMetrics",
    "Page.getNavigationHistory",
    "Target.getBrowserContexts",
    "Target.getTargetInfo",
    "Target.getTargets",
];

pub fn is_read_only(method: &str) -> bool {
    READ_ONLY_METHODS.contains(&method)
}

/// A command reaches only its page target unless it has none or can address other targets.
fn reaches_only(method: &str, target_id: Option<&str>) -> Option<String> {
    let domain = method.split_once('.').map_or(method, |(domain, _)| domain);
    target_id
        .filter(|_| !matches!(domain, "Target" | "Browser"))
        .map(str::to_string)
}

/// Monotonic across endpoints, so an endpoint record can never restart below a watermark.
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
struct EndpointTaint {
    browser_wide: u64,
    targets: HashMap<String, u64>,
}

static TAINT: LazyLock<Mutex<HashMap<String, EndpointTaint>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn taint() -> std::sync::MutexGuard<'static, HashMap<String, EndpointTaint>> {
    TAINT.lock().unwrap_or_else(|error| error.into_inner())
}

/// Read before a device is applied; the record is valid only while nothing later taints it.
pub fn watermark() -> u64 {
    SEQUENCE.load(Ordering::Acquire)
}

/// Call before dispatching a raw command: a command that fails may still have been delivered.
pub fn note(endpoint: &str, method: &str, target_id: Option<&str>) {
    if is_read_only(method) {
        return;
    }
    let mut taint = taint();
    let seq = SEQUENCE.fetch_add(1, Ordering::AcqRel) + 1;
    let endpoint = taint.entry(endpoint.to_string()).or_default();
    match reaches_only(method, target_id) {
        Some(target_id) => {
            endpoint.targets.insert(target_id, seq);
        }
        None => endpoint.browser_wide = seq,
    }
}

/// No raw command that could reach `target_id` was noted after `since`.
pub fn untouched_since(endpoint: &str, target_id: &str, since: u64) -> bool {
    taint().get(endpoint).is_none_or(|endpoint| {
        endpoint.browser_wide <= since
            && endpoint
                .targets
                .get(target_id)
                .is_none_or(|tainted| *tainted <= since)
    })
}

/// Drops per-target marks of targets that a fresh browser inventory no longer lists.
pub fn retain_targets(endpoint: &str, present: &BTreeSet<String>) {
    if let Some(endpoint) = taint().get_mut(endpoint) {
        endpoint
            .targets
            .retain(|target_id, _| present.contains(target_id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_listed_read_only_queries_leave_a_recorded_device_untouched() {
        let endpoint = "ws://raw-cdp-test/read-only";
        let since = watermark();
        for method in READ_ONLY_METHODS {
            note(endpoint, method, Some("tab"));
            note(endpoint, method, None);
        }
        assert!(untouched_since(endpoint, "tab", since));
        note(endpoint, "Network.setUserAgentOverride", Some("tab"));
        assert!(!untouched_since(endpoint, "tab", since));
        assert!(
            untouched_since(endpoint, "other", since),
            "a page-targeted write reaches only its tab"
        );
        assert!(
            untouched_since(endpoint, "tab", watermark()),
            "a device recorded after the write is not tainted by it"
        );
    }

    #[test]
    fn target_less_and_target_domain_commands_taint_every_tab_of_the_endpoint() {
        let endpoint = "ws://raw-cdp-test/browser-wide";
        let since = watermark();
        note(endpoint, "Target.sendMessageToTarget", Some("tab"));
        assert!(!untouched_since(endpoint, "other", since));
        let since = watermark();
        note(endpoint, "Storage.clearDataForOrigin", None);
        assert!(!untouched_since(endpoint, "any", since));
        assert!(
            untouched_since("ws://raw-cdp-test/another-browser", "any", since),
            "another browser is not affected"
        );
    }

    #[test]
    fn a_mark_is_shared_by_every_runtime_of_the_endpoint_and_pruned_with_its_target() {
        let endpoint = "ws://raw-cdp-test/shared";
        let since = watermark();
        // Any runtime attached to the endpoint notes under the same key.
        note(endpoint, "Runtime.evaluate", Some("tab"));
        assert!(!untouched_since(endpoint, "tab", since));
        retain_targets(endpoint, &BTreeSet::new());
        assert!(untouched_since(endpoint, "tab", since));
    }
}
