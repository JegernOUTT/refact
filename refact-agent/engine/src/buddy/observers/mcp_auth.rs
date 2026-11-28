use chrono::{DateTime, Utc};

use crate::buddy::observers::{BuddyObserver, ObserverContext};
use crate::buddy::settings::BuddySettings;
use crate::buddy::types::{BuddyFact, BuddyFactKind};
use crate::app_state::AppState;
use crate::integrations::mcp::mcp_auth::needs_refresh_at;
use crate::integrations::mcp::session_mcp::{MCPAuthStatus, SessionMCP};

const FAILURE_THRESHOLD: u64 = 3;

pub struct McpAuthObserver;

pub struct McpSessionSnapshot {
    pub id: String,
    pub auth_status: MCPAuthStatus,
    pub failed_calls: u64,
    pub expires_at_ms: Option<i64>,
    pub has_refresh_token: bool,
}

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
        let session_entries = {
            let integration_sessions = gcx.integrations.integration_sessions.clone();
            let integration_sessions = integration_sessions.lock().await;
            integration_sessions
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect::<Vec<_>>()
        };
        let now = ctx.now;
        let mut snaps = vec![];
        for (key, session_arc) in session_entries {
            let (auth_status, metrics_arc, config_path) = {
                let mut session_locked = session_arc.lock().await;
                let mcp = match session_locked.as_any_mut().downcast_mut::<SessionMCP>() {
                    Some(s) => s,
                    None => continue,
                };
                (
                    mcp.auth_status.clone(),
                    mcp.metrics.clone(),
                    mcp.config_path.clone(),
                )
            };
            let failed_calls = metrics_arc.lock().await.metrics.failed_calls;
            let tokens =
                match crate::integrations::mcp::mcp_auth::load_private_tokens(&gcx.gcx.config_dir, &config_path).await {
                    Ok(tokens) => tokens,
                    Err(error) => { tracing::warn!(%error, "Could not inspect MCP OAuth credentials"); continue; }
                };
            let expires_at_ms = tokens
                .as_ref()
                .filter(|tokens| tokens.expires_at > 0)
                .map(|tokens| tokens.expires_at);
            let has_refresh_token = tokens
                .as_ref()
                .map(|tokens| !tokens.refresh_token.is_empty())
                .unwrap_or(false);
            snaps.push(McpSessionSnapshot {
                id: key,
                auth_status,
                failed_calls,
                expires_at_ms,
                has_refresh_token,
            });
        }
        detect_mcp_auth_facts(&snaps, now)
    }
}
