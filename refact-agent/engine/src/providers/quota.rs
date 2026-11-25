use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Number;
use refact_runtime_api::event_bus::metadata_payloads::QuotaUnavailableReason;

pub const PROVIDER_QUOTA_CACHE_TTL_SECONDS: u64 = 60;
pub const PROVIDER_QUOTA_CACHE_CAPACITY: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderQuotaSource {
    ClaudeCode,
    OpenaiCodex,
    #[serde(rename = "openrouter")]
    OpenRouter,
    Opencode,
    GoogleAntigravity,
    XaiOauth,
    Litellm,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderQuotaWindow {
    pub id: String,
    pub label: String,
    pub used_percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub used: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_after_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ProviderQuotaFactValue {
    String(String),
    Number(Number),
    Boolean(bool),
    Null,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderQuotaFact {
    pub id: String,
    pub label: String,
    pub value: ProviderQuotaFactValue,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderQuotaSnapshot {
    pub provider_name: String,
    pub base_provider: String,
    pub source: ProviderQuotaSource,
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    #[serde(default)]
    pub windows: Vec<ProviderQuotaWindow>,
    #[serde(default)]
    pub facts: Vec<ProviderQuotaFact>,
    pub fetched_at: String,
    pub stale: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub litellm: Option<serde_json::Value>,
}

impl ProviderQuotaSnapshot {
    pub fn unavailable(provider: impl Into<String>, base_provider: impl Into<String>) -> Self {
        Self {
            provider_name: provider.into(),
            base_provider: base_provider.into(),
            source: ProviderQuotaSource::Unavailable,
            available: false,
            error: None,
            plan: None,
            windows: Vec::new(),
            facts: Vec::new(),
            fetched_at: ProviderQuotaCache::now_iso_timestamp(),
            stale: false,
            litellm: None,
        }
    }

    pub fn error(
        provider: impl Into<String>,
        base_provider: impl Into<String>,
        source: ProviderQuotaSource,
        error: impl Into<String>,
    ) -> Self {
        Self {
            provider_name: provider.into(),
            base_provider: base_provider.into(),
            source,
            available: false,
            error: Some(error.into()),
            plan: None,
            windows: Vec::new(),
            facts: Vec::new(),
            fetched_at: ProviderQuotaCache::now_iso_timestamp(),
            stale: false,
            litellm: None,
        }
    }
}

#[derive(Debug, Clone)]
struct ProviderQuotaCacheEntry {
    inserted_at: u64,
    snapshot: ProviderQuotaSnapshot,
    identity: ProviderQuotaIdentity,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct ProviderQuotaIdentity(pub(super) [u8; 32]);

impl std::fmt::Debug for ProviderQuotaIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProviderQuotaIdentity(..)")
    }
}

#[derive(Debug, Clone)]
pub struct ProviderQuotaCache {
    entries: HashMap<String, ProviderQuotaCacheEntry>,
    requests: HashMap<String, Weak<()>>,
    flights: HashMap<(String, ProviderQuotaIdentity), Weak<()>>,
    observations: std::collections::BTreeMap<String, (Option<u64>, QuotaObservation)>,
    deletions: HashMap<String, Weak<()>>,
    capacity: usize,
    ttl_seconds: u64,
}

impl Default for ProviderQuotaCache {
    fn default() -> Self {
        Self::new(
            PROVIDER_QUOTA_CACHE_CAPACITY,
            PROVIDER_QUOTA_CACHE_TTL_SECONDS,
        )
    }
}

impl ProviderQuotaCache {
    pub fn new(capacity: usize, ttl_seconds: u64) -> Self {
        Self {
            entries: HashMap::new(),
            requests: HashMap::new(),
            flights: HashMap::new(),
            observations: Default::default(),
            deletions: HashMap::new(),
            capacity: capacity.max(1),
            ttl_seconds,
        }
    }

    pub fn now_timestamp() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0)
    }

    pub fn now_iso_timestamp() -> String {
        chrono::Utc::now().to_rfc3339()
    }

    pub(super) fn begin_delete(&mut self, provider: &str) -> Arc<()> {
        self.deletions.retain(|_, guard| guard.strong_count() != 0);
        if let Some(guard) = self.deletions.get(provider).and_then(Weak::upgrade) {
            return guard;
        }
        self.invalidate(provider);
        let guard = Arc::new(());
        self.deletions
            .insert(provider.to_string(), Arc::downgrade(&guard));
        guard
    }

    pub(super) fn request_generation(&mut self, provider: &str) -> Option<Arc<()>> {
        if self
            .deletions
            .get(provider)
            .is_some_and(|guard| guard.strong_count() != 0)
        {
            return None;
        }
        self.requests
            .retain(|_, generation| generation.strong_count() != 0);
        if let Some(generation) = self.requests.get(provider).and_then(Weak::upgrade) {
            return Some(generation);
        }
        let generation = Arc::new(());
        self.requests
            .insert(provider.to_string(), Arc::downgrade(&generation));
        Some(generation)
    }

    pub(super) fn start_flight(
        &mut self,
        provider: &str,
        identity: &ProviderQuotaIdentity,
    ) -> Option<Arc<()>> {
        self.flights.retain(|_, flight| flight.strong_count() != 0);
        let key = (provider.to_owned(), identity.clone());
        if self.flights.contains_key(&key) {
            return None;
        }
        let flight = Arc::new(());
        self.flights.insert(key, Arc::downgrade(&flight));
        Some(flight)
    }

    pub(super) fn request_is_current(&self, provider: &str, generation: &Arc<()>) -> bool {
        self.requests
            .get(provider)
            .is_some_and(|current| current.ptr_eq(&Arc::downgrade(generation)))
    }

    pub(super) fn get_fresh(
        &self,
        provider: &str,
        identity: &ProviderQuotaIdentity,
        now: u64,
    ) -> Option<ProviderQuotaSnapshot> {
        self.entries
            .get(provider)
            .filter(|entry| &entry.identity == identity)
            .and_then(|entry| {
                now.saturating_sub(entry.inserted_at)
                    .lt(&self.ttl_seconds)
                    .then(|| entry.snapshot.clone())
            })
    }

    pub(super) fn get_stale(
        &self,
        provider: &str,
        identity: &ProviderQuotaIdentity,
    ) -> Option<ProviderQuotaSnapshot> {
        self.entries
            .get(provider)
            .filter(|entry| &entry.identity == identity)
            .map(|entry| entry.snapshot.clone())
    }

    pub fn invalidate(&mut self, provider: &str) -> Option<ProviderQuotaSnapshot> {
        self.requests.remove(provider);
        self.observations.remove(provider);
        self.entries.remove(provider).map(|entry| entry.snapshot)
    }

    fn insert_at(
        &mut self,
        provider: String,
        identity: ProviderQuotaIdentity,
        snapshot: ProviderQuotaSnapshot,
        now: u64,
    ) {
        if !self.entries.contains_key(&provider) && self.entries.len() >= self.capacity {
            if let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.inserted_at)
                .map(|(key, _)| key.clone())
            {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(
            provider,
            ProviderQuotaCacheEntry {
                inserted_at: now,
                snapshot,
                identity,
            },
        );
    }

    pub(super) fn insert(
        &mut self,
        provider: String,
        identity: ProviderQuotaIdentity,
        snapshot: ProviderQuotaSnapshot,
    ) {
        self.insert_at(provider, identity, snapshot, Self::now_timestamp());
    }

    pub(crate) fn forget_observations(&mut self, provider: &str) -> bool {
        let observed = self.observations.contains_key(provider);
        self.invalidate(provider);
        observed
    }

    pub(crate) fn record_observation(
        &mut self,
        snapshot: &ProviderQuotaSnapshot,
        revision: Option<u64>,
    ) -> bool {
        if self.observations.len() >= self.capacity
            && !self.observations.contains_key(&snapshot.provider_name)
        {
            return false;
        }
        self.observations
            .insert(
                snapshot.provider_name.clone(),
                (revision, QuotaObservation::from_quota(snapshot)),
            )
            .is_some_and(|(previous, _)| previous != revision)
    }

    pub(crate) fn forget_displaced_observation(
        &mut self,
        provider: &str,
        revision: Option<&u64>,
    ) -> bool {
        if self
            .observations
            .get(provider)
            .is_some_and(|(previous, _)| previous.as_ref() != revision)
        {
            self.forget_observations(provider)
        } else {
            false
        }
    }

    pub(crate) fn observations(
        &self,
    ) -> &std::collections::BTreeMap<String, (Option<u64>, QuotaObservation)> {
        &self.observations
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct QuotaObservation {
    pub provider_name: String,
    pub base_provider: String,
    pub source: ProviderQuotaSource,
    pub available: bool,
    pub windows: Vec<ProviderQuotaWindow>,
    pub facts: Vec<ProviderQuotaFact>,
    pub fetched_at: String,
    pub stale: bool,
    pub observed_at: Option<String>,
    pub stale_after: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<QuotaUnavailableReason>,
}

impl QuotaObservation {
    pub(crate) fn pending(name: &str, base: &str, reason: QuotaUnavailableReason) -> Self {
        Self {
            provider_name: name.to_owned(),
            base_provider: base.to_owned(),
            source: ProviderQuotaSource::Unavailable,
            available: false,
            windows: Vec::new(),
            facts: Vec::new(),
            fetched_at: String::new(),
            stale: false,
            observed_at: None,
            stale_after: None,
            reason: Some(reason),
        }
    }

    fn from_quota(snapshot: &ProviderQuotaSnapshot) -> Self {
        let normalize_timestamp = |value: &str| {
            chrono::DateTime::parse_from_rfc3339(value)
                .map(|value| value.to_utc().to_rfc3339())
                .ok()
                .or_else(|| {
                    value.parse::<i64>().ok().and_then(|value| {
                        chrono::DateTime::from_timestamp(value, 0).map(|value| value.to_rfc3339())
                    })
                })
        };
        let windows = snapshot
            .windows
            .iter()
            .take(32)
            .enumerate()
            .map(|(index, input)| {
                const FIXED_WINDOWS: &[&str] = &[
                    "five_hour",
                    "seven_day",
                    "seven_day_sonnet",
                    "seven_day_opus",
                    "seven_day_oauth_apps",
                    "seven_day_cowork",
                    "seven_day_omelette",
                    "rate_limit_primary",
                    "rate_limit_secondary",
                    "code_review_primary",
                    "code_review_secondary",
                    "credits",
                    "rolling",
                    "weekly",
                    "monthly",
                    "requests",
                    "tokens",
                ];
                let id = if FIXED_WINDOWS.contains(&input.id.as_str()) {
                    input.id.clone()
                } else {
                    format!("window_{index}")
                };
                ProviderQuotaWindow {
                    label: id.replace('_', " "),
                    id,
                    used_percent: input.used_percent.filter(|value| value.is_finite()),
                    limit: input.limit.filter(|value| value.is_finite()),
                    used: input.used.filter(|value| value.is_finite()),
                    remaining: input.remaining.filter(|value| value.is_finite()),
                    reset_at: input.reset_at.as_deref().and_then(normalize_timestamp),
                    reset_after_seconds: input.reset_after_seconds,
                    window_seconds: input.window_seconds,
                    status: None,
                }
            })
            .collect();
        let facts = snapshot
            .facts
            .iter()
            .take(16)
            .filter_map(|input| {
                const FIXED_FACTS: &[&str] = &[
                    "used_credits",
                    "monthly_limit",
                    "currency",
                    "credit_balance",
                    "credits_unlimited",
                    "reset_credits_available",
                    "balance",
                    "spend",
                    "max_budget",
                    "remaining",
                ];
                if !FIXED_FACTS.contains(&input.id.as_str()) {
                    return None;
                }
                let value = match &input.value {
                    ProviderQuotaFactValue::String(value)
                        if input.id == "currency"
                            && matches!(value.as_str(), "USD" | "EUR" | "GBP") =>
                    {
                        input.value.clone()
                    }
                    ProviderQuotaFactValue::String(value) => {
                        ProviderQuotaFactValue::Number(value.parse::<Number>().ok()?)
                    }
                    _ => input.value.clone(),
                };
                Some(ProviderQuotaFact {
                    id: input.id.clone(),
                    label: input.id.replace('_', " "),
                    value,
                    unit: input
                        .unit
                        .as_deref()
                        .filter(|&unit| unit == "USD")
                        .map(str::to_owned),
                })
            })
            .collect();
        let observed_at = snapshot
            .available
            .then(|| normalize_timestamp(&snapshot.fetched_at))
            .flatten();
        let stale_after = observed_at.as_deref().and_then(|value| {
            let observed = chrono::DateTime::parse_from_rfc3339(value).ok()?;
            observed
                .checked_add_signed(chrono::Duration::seconds(
                    PROVIDER_QUOTA_CACHE_TTL_SECONDS as i64,
                ))
                .map(|deadline| deadline.to_rfc3339())
        });
        Self {
            provider_name: snapshot.provider_name.clone(),
            base_provider: snapshot.base_provider.clone(),
            source: snapshot.source,
            available: snapshot.available,
            windows,
            facts,
            fetched_at: normalize_timestamp(&snapshot.fetched_at).unwrap_or_default(),
            stale: snapshot.stale,
            observed_at,
            stale_after,
            reason: if snapshot.error.is_some() {
                Some(QuotaUnavailableReason::RefreshFailed)
            } else if !snapshot.available {
                Some(QuotaUnavailableReason::Unavailable)
            } else {
                None
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_observation_excludes_raw_upstream_fields_and_preserves_last_known_date() {
        let mut snapshot = ProviderQuotaSnapshot::error(
            "codex",
            "openai_codex",
            ProviderQuotaSource::OpenaiCodex,
            "raw-provider-error",
        );
        snapshot.available = true;
        snapshot.stale = true;
        snapshot.plan = Some("private-account-plan".into());
        snapshot.fetched_at = "2026-01-01T00:00:00+00:00".into();
        snapshot.litellm = Some(serde_json::json!({"account_id": "private-account-id"}));
        snapshot.windows.push(ProviderQuotaWindow {
            id: "private-window-id".into(),
            label: "private-window-label".into(),
            used_percent: Some(25.0),
            limit: None,
            used: None,
            remaining: None,
            reset_at: Some("private-reset-value".into()),
            reset_after_seconds: None,
            window_seconds: None,
            status: Some("private-status".into()),
        });
        let payload = serde_json::to_value(QuotaObservation::from_quota(&snapshot)).unwrap();
        assert_eq!(payload["reason"], "refresh_failed");
        assert_eq!(payload["observed_at"], "2026-01-01T00:00:00+00:00");
        assert_eq!(payload["stale_after"], "2026-01-01T00:01:00+00:00");
        assert_eq!(payload["windows"][0]["used_percent"], 25.0);
        assert!(!payload.to_string().contains("private-"));
        assert!(!payload.to_string().contains("raw-provider-error"));
    }

    #[test]
    fn one_quota_flight_per_identity_without_blocking_replacement() {
        let mut cache = ProviderQuotaCache::default();
        let prior = ProviderQuotaIdentity([1; 32]);
        let replacement = ProviderQuotaIdentity([2; 32]);
        let old = cache.start_flight("codex", &prior).unwrap();
        assert!(cache.start_flight("codex", &prior).is_none());
        assert!(cache.start_flight("codex", &replacement).is_some());
        drop(old);
        assert!(cache.start_flight("codex", &prior).is_some());
    }

    #[test]
    fn cache_respects_refresh_age_and_capacity() {
        let mut cache = ProviderQuotaCache::new(2, 60);
        let identity = ProviderQuotaIdentity([1; 32]);
        cache.insert_at(
            "one".to_string(),
            identity.clone(),
            ProviderQuotaSnapshot::unavailable("one", "x"),
            10,
        );
        cache.insert_at(
            "two".to_string(),
            identity.clone(),
            ProviderQuotaSnapshot::unavailable("two", "x"),
            20,
        );
        assert!(cache.get_fresh("one", &identity, 69).is_some());
        assert!(cache.get_fresh("one", &identity, 70).is_none());

        cache.insert_at(
            "three".to_string(),
            identity.clone(),
            ProviderQuotaSnapshot::unavailable("three", "x"),
            30,
        );
        assert_eq!(cache.len(), 2);
        assert!(cache.get_fresh("one", &identity, 30).is_none());
        assert!(cache.get_fresh("two", &identity, 30).is_some());
    }

    #[test]
    fn cache_supports_stale_reads_and_invalidation() {
        let mut cache = ProviderQuotaCache::new(2, 1);
        let identity = ProviderQuotaIdentity([1; 32]);
        cache.insert_at(
            "one".to_string(),
            identity.clone(),
            ProviderQuotaSnapshot::unavailable("one", "x"),
            10,
        );

        assert!(cache.get_fresh("one", &identity, 11).is_none());
        assert!(cache.get_stale("one", &identity).is_some());
        assert!(cache.get_stale("one", &ProviderQuotaIdentity([2; 32])).is_none());
        assert!(cache.invalidate("one").is_some());
        assert!(cache.get_stale("one", &identity).is_none());
    }
}
