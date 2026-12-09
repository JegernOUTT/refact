use chrono::{DateTime, Utc};

use crate::buddy::observers::{BuddyObserver, ObserverContext};
use crate::buddy::settings::BuddySettings;
use crate::buddy::types::{BuddyFact, BuddyFactKind};
use crate::app_state::AppState;
pub use crate::wiring::integrations::McpSessionSnapshot;
use crate::wiring::integrations::{needs_refresh_at, MCPAuthStatus};

const FAILURE_THRESHOLD: u64 = 3;

pub struct McpAuthObserver;

pub fn detect_mcp_auth_facts(snaps: &[McpSessionSnapshot], now: DateTime<Utc>) -> Vec<BuddyFact> {
    let mut facts = vec![];
    let now_ms = now.timestamp_millis();

    for snap in snaps {
        let refresh_due = !snap.has_refresh_token
            && snap
                .expires_at_ms
                .map(|exp| needs_refresh_at(exp, now_ms))
                .unwrap_or(false);
        let needs_auth = matches!(
            snap.auth_status,
            MCPAuthStatus::NeedsLogin | MCPAuthStatus::NeedsReauth | MCPAuthStatus::Error(_)
        );
        if refresh_due || needs_auth {
            let expires_iso = snap
                .expires_at_ms
                .and_then(|ms| DateTime::from_timestamp(ms / 1000, 0))
                .map(|dt| dt.to_rfc3339())
                .unwrap_or_default();
            facts.push(BuddyFact {
                kind: BuddyFactKind::McpAuthExpired,
                key: format!("mcp:auth_expiring:{}", snap.id),
                source: "mcp_auth",
                payload: serde_json::json!({
                    "mcp_id": snap.id,
                    "expires_at": expires_iso,
                    "failure_count": snap.failed_calls,
                }),
                seen_at: now,
                confidence: 0.95,
            });
        }
        if snap.failed_calls >= FAILURE_THRESHOLD {
            facts.push(BuddyFact {
                kind: BuddyFactKind::IntegrationFailing,
                key: format!("integration:failing:{}", snap.id),
                source: "mcp_auth",
                payload: serde_json::json!({
                    "mcp_id": snap.id,
                    "failure_count": snap.failed_calls,
                }),
                seen_at: now,
                confidence: 0.85,
            });
        }
    }
    facts
}

#[async_trait::async_trait]
impl BuddyObserver for McpAuthObserver {
    fn id(&self) -> &'static str {
        "mcp_auth"
    }

    fn cadence_seconds(&self) -> u64 {
        600
    }

    fn requires_setting(&self, settings: &BuddySettings) -> bool {
        settings.observers.mcp_auth
    }

    async fn observe(&self, gcx: AppState, ctx: &ObserverContext) -> Vec<BuddyFact> {
        let snaps = crate::wiring::integrations::mcp_session_snapshots(&gcx).await;
        detect_mcp_auth_facts(&snaps, ctx.now)
    }
}
