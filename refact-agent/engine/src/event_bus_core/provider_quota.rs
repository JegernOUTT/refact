//! Provider quota refresh queue and quota publishing (moved from `event_bus::providers`).
//! The provider catalog producer and the quota refresh worker stay in `crate::event_bus::providers`.

use std::collections::BTreeSet;

use refact_runtime_api::event_bus::metadata_payloads::{ProviderItems, QuotaUnavailableReason};
use refact_runtime_api::event_bus::Topic;
use serde::Serialize;
use tokio::sync::Notify;

use super::{hub::Partition, project_key};
use crate::global_context::GlobalContext;
use crate::providers::quota::{ProviderQuotaCache, QuotaObservation};
use crate::providers::ProviderRegistry;

const MAX_QUOTA_ROWS: usize = 100;

#[derive(Default)]
pub(crate) struct RefreshQueue {
    pub(crate) requests: parking_lot::Mutex<RefreshState>,
    pub(crate) ready: Notify,
}

#[derive(Clone, Default)]
pub(crate) struct RefreshRequests {
    pub(crate) all: bool,
    pub(crate) named: BTreeSet<String>,
}

#[derive(Default)]
pub(crate) struct RefreshState {
    pub(crate) pending: RefreshRequests,
    pub(crate) active: RefreshRequests,
}

impl RefreshQueue {
    pub(crate) fn enqueue(&self, name: Option<String>, explicit: bool) {
        let mut state = self.requests.lock();
        if explicit
            && (state.active.all
                || name
                    .as_ref()
                    .is_some_and(|name| state.active.named.contains(name)))
        {
            return;
        }
        let requests = &mut state.pending;
        match name {
            Some(name) if !requests.all => {
                requests.named.insert(name);
                if requests.named.len() > MAX_QUOTA_ROWS {
                    requests.all = true;
                    requests.named.clear();
                }
            }
            None => {
                requests.all = true;
                requests.named.clear();
            }
            _ => {}
        }
        self.ready.notify_one();
    }

    pub(crate) fn begin(&self) -> RefreshRequests {
        let mut state = self.requests.lock();
        let wanted = std::mem::take(&mut state.pending);
        state.active.clone_from(&wanted);
        wanted
    }

    pub(crate) fn finish(&self) {
        self.requests.lock().active = RefreshRequests::default();
    }
}

pub(crate) fn quota_supported(provider: &dyn crate::providers::traits::ProviderTrait) -> bool {
    let base = provider.base_provider_name();
    match base {
        "zhipu" => {
            return provider
                .as_any()
                .downcast_ref::<crate::providers::zhipu::ZhipuProvider>()
                .is_some_and(|p| p.quota_endpoint().is_some())
        }
        "opencode" => {
            return provider
                .as_any()
                .downcast_ref::<crate::providers::opencode::OpenCodeProvider>()
                .is_some_and(|p| p.effective_usage_endpoint().is_some())
        }
        "claude_code" => {
            return provider
                .as_any()
                .downcast_ref::<crate::providers::claude_code::ClaudeCodeProvider>()
                .is_some_and(|p| p.is_subscription())
        }
        _ => {}
    }
    matches!(
        base,
        "openai_codex" | "openrouter" | "google_antigravity" | "xai_oauth" | "litellm"
    )
}

pub(crate) fn publish(gcx: &GlobalContext, topic: Topic, payload: &impl Serialize, reset: bool) {
    let key = project_key(gcx, topic);
    let result = if reset {
        gcx.event_bus
            .reset(Partition::Project, key.clone(), payload)
    } else {
        gcx.event_bus
            .replace(Partition::Project, key.clone(), payload)
    };
    if result.is_err() {
        gcx.event_bus.invalidate(
            Partition::Project,
            key,
            refact_runtime_api::event_bus::GapReason::SourceLag,
        );
        tracing::warn!(
            topic = topic.name(),
            "provider projection could not be published"
        );
    }
}

pub(crate) fn publish_quota(
    gcx: &GlobalContext,
    registry: &ProviderRegistry,
    cache: &ProviderQuotaCache,
    reset: bool,
) {
    let sorted = registry
        .iter()
        .filter(|(_, provider)| !provider.is_hidden_from_list())
        .collect::<std::collections::BTreeMap<_, _>>();
    let quotas: Vec<_> = sorted
        .iter()
        .take(MAX_QUOTA_ROWS)
        .map(|(&name, provider)| {
            let base = provider.base_provider_name();
            if !quota_supported(*provider) {
                return QuotaObservation::pending(name, base, QuotaUnavailableReason::Unsupported);
            }
            cache
                .observations()
                .get(name)
                .filter(|(revision, _)| {
                    revision.as_ref() == registry.instance_revisions().get(name)
                })
                .map(|(_, value)| value.clone())
                .unwrap_or_else(|| {
                    QuotaObservation::pending(name, base, QuotaUnavailableReason::NotObserved)
                })
        })
        .collect();
    let revision = |name: &str| registry.instance_revisions().get(name).copied();
    let account = ProviderItems {
        providers: quotas
            .iter()
            .filter(|quota| matches!(quota.base_provider.as_str(), "openrouter" | "litellm"))
            .map(|quota| AccountObservation {
                provider_name: &quota.provider_name,
                base_provider: &quota.base_provider,
                available: quota.available,
                observed_at: quota.observed_at.as_deref(),
                stale_after: quota.stale_after.as_deref(),
                facts: &quota.facts,
                windows: &quota.windows,
                source: &quota.source,
                stale: quota.stale,
                revision: revision(&quota.provider_name),
                reason: quota.reason,
            })
            .collect(),
    };
    publish(gcx, Topic::ProviderAccount, &account, reset);
    publish(
        gcx,
        Topic::ProviderQuota,
        &QuotaRows {
            quotas: quotas
                .iter()
                .map(|quota| QuotaRow {
                    quota,
                    revision: revision(&quota.provider_name),
                })
                .collect(),
            truncated: sorted.len() > MAX_QUOTA_ROWS,
        },
        reset,
    );
}

#[derive(Serialize)]
struct QuotaRows<'a> {
    quotas: Vec<QuotaRow<'a>>,
    truncated: bool,
}

#[derive(Serialize)]
struct QuotaRow<'a> {
    #[serde(flatten)]
    quota: &'a QuotaObservation,
    revision: Option<u64>,
}

#[derive(Serialize)]
struct AccountObservation<'a> {
    provider_name: &'a str,
    base_provider: &'a str,
    available: bool,
    observed_at: Option<&'a str>,
    stale_after: Option<&'a str>,
    facts: &'a [crate::providers::quota::ProviderQuotaFact],
    windows: &'a [crate::providers::quota::ProviderQuotaWindow],
    source: &'a crate::providers::quota::ProviderQuotaSource,
    stale: bool,
    revision: Option<u64>,
    reason: Option<QuotaUnavailableReason>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_duplicate_coalesces_but_replaced_identity_runs_next() {
        let queue = RefreshQueue::default();
        queue.enqueue(Some("codex".into()), true);
        queue.enqueue(Some("codex".into()), true);
        let first = queue.begin();
        assert_eq!(first.named.len(), 1);
        queue.enqueue(Some("codex".into()), true);
        assert!(queue.requests.lock().pending.named.is_empty());
        queue.enqueue(Some("codex".into()), false);
        queue.finish();
        assert!(queue.begin().named.contains("codex"));
    }
}
