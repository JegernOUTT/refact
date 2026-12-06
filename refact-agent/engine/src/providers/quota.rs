use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Number;
use sha2::{Digest, Sha256};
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
    Zhipu,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
}

fn public_status(value: &str) -> Option<String> {
    Some(
        match value
            .trim()
            .to_ascii_lowercase()
            .replace(['-', ' '], "_")
            .as_str()
        {
            "ok" | "active" | "available" => "Available",
            "rate_limited" | "limit_reached" | "exhausted" => "Limit reached",
            "blocked" | "not_allowed" => "Blocked",
            "over_budget" => "Over budget",
            "disabled" => "Disabled",
            "inactive" => "Inactive",
            _ => return None,
        }
        .into(),
    )
}

pub(super) fn quota_unit(value: &str) -> Option<String> {
    matches!(
        value,
        "USD" | "EUR" | "GBP" | "JPY" | "requests" | "tokens" | "credits" | "%"
    )
    .then(|| value.to_owned())
}

fn public_plan(value: &str) -> Option<String> {
    Some(
        match value.trim().to_ascii_lowercase().as_str() {
            "free" => "Free",
            "plus" => "Plus",
            "pro" => "Pro",
            "team" => "Team",
            "business" => "Business",
            "enterprise" => "Enterprise",
            "edu" => "Education",
            "go" => "Go",
            "max" => "Max",
            _ => return None,
        }
        .into(),
    )
}

fn public_model_family(label: &str) -> Option<&'static str> {
    let label = label.to_ascii_lowercase();
    let words: Vec<_> = label.split(|c: char| !c.is_ascii_alphanumeric()).collect();
    [
        (&["gemini", "flash"][..], "Gemini Flash"),
        (&["gemini", "pro"][..], "Gemini Pro"),
        (&["gemini"][..], "Gemini"),
        (&["claude", "opus"][..], "Claude Opus"),
        (&["claude", "sonnet"][..], "Claude Sonnet"),
        (&["claude"][..], "Claude"),
        (&["fable"][..], "Fable"),
        (&["codex", "spark"][..], "Codex Spark"),
        (&["gpt", "oss"][..], "GPT-OSS"),
    ]
    .into_iter()
    .find_map(|(parts, name)| {
        parts
            .iter()
            .all(|part| words.contains(part))
            .then_some(name)
    })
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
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
            plan: None,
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
                    "key_budget",
                    "user_budget",
                    "extra_usage",
                    "key_usage_daily",
                    "key_usage_weekly",
                    "key_usage_monthly",
                    "free_model_daily_requests",
                    "effective_budget",
                    "rate_limit_state",
                    "code_review_state",
                    "zhipu_five_hour_tokens",
                    "zhipu_weekly_tokens",
                    "zhipu_monthly_mcp",
                    "antigravity_third_party_five_hour",
                    "antigravity_third_party_weekly",
                ];
                let (id, label) = if FIXED_WINDOWS.contains(&input.id.as_str()) {
                    let label = match input.id.as_str() {
                        "credits" => "API key budget".into(),
                        "five_hour" => "Current session".into(),
                        "antigravity_third_party_five_hour" => {
                            "Claude and GPT models · 5 hours".into()
                        }
                        "antigravity_third_party_weekly" => "Claude and GPT models · weekly".into(),
                        "zhipu_five_hour_tokens" => "Coding Plan tokens · 5 hours".into(),
                        "zhipu_weekly_tokens" => "Coding Plan tokens · weekly".into(),
                        "zhipu_monthly_mcp" => "Coding Plan MCP · monthly".into(),
                        "seven_day" => "Current week — all models".into(),
                        "rate_limit_primary" => "Primary rate limit".into(),
                        "rate_limit_secondary" => "Secondary rate limit".into(),
                        _ => input.id.replace('_', " "),
                    };
                    (input.id.clone(), label)
                } else {
                    let digest = Sha256::digest(input.id.as_bytes());
                    let id = format!("meter_{:x}", digest);
                    let family = matches!(
                        snapshot.source,
                        ProviderQuotaSource::GoogleAntigravity
                            | ProviderQuotaSource::ClaudeCode
                            | ProviderQuotaSource::OpenaiCodex
                    )
                    .then(|| public_model_family(&input.label))
                    .flatten();
                    let label = match family {
                        Some(family)
                            if snapshot.source == ProviderQuotaSource::ClaudeCode
                                && input.id.starts_with("scoped_") =>
                        {
                            format!("{family} · weekly")
                        }
                        Some(family) => format!("{family} · meter {}", index + 1),
                        None => format!("Quota meter {}", index + 1),
                    };
                    (id, label)
                };
                ProviderQuotaWindow {
                    label,
                    id,
                    used_percent: input.used_percent.filter(|value| value.is_finite()),
                    limit: input.limit.filter(|value| value.is_finite()),
                    used: input.used.filter(|value| value.is_finite()),
                    remaining: input.remaining.filter(|value| value.is_finite()),
                    reset_at: input.reset_at.as_deref().and_then(normalize_timestamp),
                    reset_after_seconds: input.reset_after_seconds,
                    window_seconds: input.window_seconds,
                    status: input.status.as_deref().and_then(public_status),
                    unit: input.unit.as_deref().and_then(quota_unit),
                }
            })
            .collect();
        let facts = snapshot
            .facts
            .iter()
            .take(48)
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
                    "claude_weekly_code",
                    "claude_weekly_chat",
                    "claude_weekly_cowork",
                    "claude_weekly_other",
                    "extra_usage_enabled",
                    "extra_usage_utilization",
                    "extra_usage_disabled_reason",
                    "rate_limit_reason",
                    "has_credits",
                    "credits_granted",
                    "credits_used",
                    "credits_reset_at",
                    "overage_limit_reached",
                    "spend_control_limit",
                    "spend_control_reached",
                    "include_byok_in_limit",
                    "is_free_tier",
                    "limit_reset",
                    "byok_usage",
                    "byok_usage_daily",
                    "byok_usage_weekly",
                    "byok_usage_monthly",
                    "budget_reset_at",
                    "expires_at",
                    "blocked",
                    "rpm_limit",
                    "tpm_limit",
                    "max_parallel_requests",
                    "effective_budget_scope",
                    "effective_budget_reset",
                    "effective_budget_includes_byok",
                    "usage_daily",
                    "usage_weekly",
                    "usage_monthly",
                ];
                if !FIXED_FACTS.contains(&input.id.as_str()) {
                    return None;
                }
                let value = match &input.value {
                    ProviderQuotaFactValue::String(value)
                        if snapshot.source == ProviderQuotaSource::Litellm
                            && value == "Unlimited"
                            && matches!(
                                input.id.as_str(),
                                "max_budget" | "rpm_limit" | "tpm_limit" | "max_parallel_requests"
                            ) =>
                    {
                        input.value.clone()
                    }
                    ProviderQuotaFactValue::String(value) if input.id == "currency" => {
                        ProviderQuotaFactValue::String(quota_unit(value)?)
                    }
                    ProviderQuotaFactValue::String(value)
                        if input.id == "extra_usage_disabled_reason" =>
                    {
                        ProviderQuotaFactValue::String(match value.as_str() {
                            "Disabled by an administrator"
                            | "Not enabled"
                            | "Provider reported a restriction" => value.clone(),
                            _ => return None,
                        })
                    }
                    ProviderQuotaFactValue::String(value) if input.id == "rate_limit_reason" => {
                        ProviderQuotaFactValue::String(match value.as_str() {
                            "Weekly allowance"
                            | "Primary allowance"
                            | "Secondary allowance"
                            | "Credit allowance"
                            | "Provider-reported restriction" => value.clone(),
                            _ => return None,
                        })
                    }
                    ProviderQuotaFactValue::String(value) if input.id.ends_with("_at") => {
                        ProviderQuotaFactValue::String(normalize_timestamp(value)?)
                    }
                    ProviderQuotaFactValue::String(value)
                        if matches!(
                            input.id.as_str(),
                            "limit_reset" | "effective_budget_reset"
                        ) =>
                    {
                        ProviderQuotaFactValue::String(
                            match value.as_str() {
                                "daily" => "Daily",
                                "weekly" => "Weekly",
                                "monthly" => "Monthly",
                                _ => return None,
                            }
                            .into(),
                        )
                    }
                    ProviderQuotaFactValue::String(value)
                        if input.id == "effective_budget_scope" =>
                    {
                        ProviderQuotaFactValue::String(
                            match value.as_str() {
                                "key" => "API key",
                                "member" => "Member",
                                "workspace" => "Workspace",
                                "organization" => "Organization",
                                "account" => "Account",
                                _ => return None,
                            }
                            .into(),
                        )
                    }
                    ProviderQuotaFactValue::String(value) => {
                        ProviderQuotaFactValue::Number(value.parse::<Number>().ok()?)
                    }
                    _ => input.value.clone(),
                };
                Some(ProviderQuotaFact {
                    id: input.id.clone(),
                    label: match input.id.as_str() {
                        "claude_weekly_code" => "Weekly limit used by Claude Code".into(),
                        "claude_weekly_chat" => "Weekly limit used by chats".into(),
                        "claude_weekly_cowork" => "Weekly limit used by Cowork".into(),
                        "claude_weekly_other" => "Weekly limit used by other surfaces".into(),
                        _ => input.id.replace('_', " "),
                    },
                    value,
                    unit: input.unit.as_deref().and_then(quota_unit),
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
            plan: snapshot.plan.as_deref().and_then(public_plan),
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
    fn quota_projection_distinguishes_litellm_unlimited_zero_and_missing_limits() {
        let snapshot = crate::providers::litellm_http::quota(
            "proxy",
            serde_json::json!({
                "state":"ok", "subjects":[{"scope":"key", "state":"ok", "rpm_limit":null, "tpm_limit":0, "max_budget":{"kind":"unlimited"}}]
            }),
        );
        let observation = QuotaObservation::from_quota(&snapshot);
        let facts = serde_json::to_value(&observation.facts).unwrap();
        let value = |id: &str| {
            facts
                .as_array()
                .unwrap()
                .iter()
                .find(|fact| fact["id"] == id)
                .map(|fact| &fact["value"])
        };
        assert_eq!(value("rpm_limit"), Some(&serde_json::json!("Unlimited")));
        assert_eq!(value("max_budget"), Some(&serde_json::json!("Unlimited")));
        assert_eq!(value("tpm_limit"), Some(&serde_json::json!(0)));
        assert!(value("max_parallel_requests").is_none());
    }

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
            unit: None,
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
    fn quota_projection_keeps_known_meter_states_and_labels_without_raw_provider_text() {
        let mut snapshot = ProviderQuotaSnapshot::unavailable("google", "google_antigravity");
        snapshot.source = ProviderQuotaSource::GoogleAntigravity;
        snapshot.available = true;
        snapshot.plan = Some("pro".into());
        snapshot.windows.push(ProviderQuotaWindow {
            id: "private-bucket-key".into(),
            label: "Gemini Pro private-description".into(),
            limit: Some(100.0),
            remaining: Some(10.0),
            used: None,
            used_percent: Some(90.0),
            reset_at: Some("2026-01-01T00:00:00Z".into()),
            reset_after_seconds: None,
            window_seconds: None,
            status: Some("rate-limited".into()),
            unit: Some("requests".into()),
        });
        let observation = QuotaObservation::from_quota(&snapshot);
        assert_eq!(observation.plan.as_deref(), Some("Pro"));
        assert_eq!(
            observation.windows[0].status.as_deref(),
            Some("Limit reached")
        );
        assert_eq!(observation.windows[0].label, "Gemini Pro · meter 1");
        assert_eq!(observation.windows[0].unit.as_deref(), Some("requests"));
        assert!(!serde_json::to_string(&observation)
            .unwrap()
            .contains("private-"));
        snapshot.windows.insert(
            0,
            ProviderQuotaWindow {
                id: "another".into(),
                ..snapshot.windows[0].clone()
            },
        );
        assert_eq!(
            QuotaObservation::from_quota(&snapshot).windows[1].id,
            observation.windows[0].id
        );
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
        assert!(cache
            .get_stale("one", &ProviderQuotaIdentity([2; 32]))
            .is_none());
        assert!(cache.invalidate("one").is_some());
        assert!(cache.get_stale("one", &identity).is_none());
    }
}
