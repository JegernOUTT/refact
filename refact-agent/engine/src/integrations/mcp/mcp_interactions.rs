use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Weak};
use std::time::Duration;

use parking_lot::Mutex;
use refact_runtime_api::event_bus::Topic;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::event_bus::{hub::Partition, project_key};
use crate::global_context::GlobalContext;

use super::event_state::{now_ms, with_admitted_path};

pub const MCP_INTERACTION_TIMEOUT_SECS: u64 = 300;

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MCPInteractionKind {
    Elicitation {
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        requested_schema: Option<serde_json::Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        elicitation_id: Option<String>,
    },
    SamplingApproval {
        message_count: usize,
        max_tokens: u64,
        preview: String,
    },
}

#[derive(Serialize, Clone, Debug)]
pub struct MCPInteractionInfo {
    pub id: String,
    pub config_path: String,
    pub server_name: String,
    #[serde(flatten)]
    pub kind: MCPInteractionKind,
    pub created_at_ms: i64,
    pub timeout_at_ms: i64,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
pub struct MCPInteractionResponse {
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<serde_json::Value>,
}

struct PendingInteraction {
    info: MCPInteractionInfo,
    responder: oneshot::Sender<MCPInteractionResponse>,
}

const MAX_PENDING: usize = 32;
const MAX_INTERACTION_BYTES: usize = 64 * 1024;

#[derive(Default)]
pub(super) struct PendingInteractions(Mutex<HashMap<String, PendingInteraction>>);

pub(crate) struct InteractionReceiver {
    gcx: Weak<GlobalContext>,
    id: String,
    rx: oneshot::Receiver<MCPInteractionResponse>,
}

impl InteractionReceiver {
    pub(crate) async fn receive(
        mut self,
    ) -> Result<MCPInteractionResponse, oneshot::error::RecvError> {
        (&mut self.rx).await
    }
}

impl Drop for InteractionReceiver {
    fn drop(&mut self) {
        if let Some(gcx) = self.gcx.upgrade() {
            let mut pending = gcx.mcp_events.interactions.0.lock();
            if pending.remove(&self.id).is_some() {
                publish(&gcx, &pending, false);
            }
        }
    }
}

fn publish(gcx: &GlobalContext, pending: &HashMap<String, PendingInteraction>, reset: bool) {
    #[derive(Serialize)]
    struct Summary<'a> {
        id: &'a str,
        kind: &'static str,
        created_at_ms: i64,
        timeout_at_ms: i64,
    }
    #[derive(Serialize)]
    struct Interactions<'a> {
        interactions: Vec<Summary<'a>>,
    }

    let mut interactions: Vec<_> = pending
        .values()
        .map(|entry| Summary {
            id: &entry.info.id,
            kind: match &entry.info.kind {
                MCPInteractionKind::SamplingApproval {
                    ..
                } => "sampling_approval",
                MCPInteractionKind::Elicitation {
                    ..
                } => "elicitation",
            },
            created_at_ms: entry.info.created_at_ms,
            timeout_at_ms: entry.info.timeout_at_ms,
        })
        .collect();
    interactions.sort_by_key(|row| (row.created_at_ms, row.id));
    let key = project_key(gcx, Topic::McpInteractions);
    let payload = Interactions {
        interactions,
    };
    if reset {
        let _ = gcx.event_bus.reset(Partition::Project, key, &payload);
    } else {
        let _ = gcx.event_bus.replace(Partition::Project, key, &payload);
    }
}

pub(super) fn publish_current(gcx: &GlobalContext) {
    publish(gcx, &gcx.mcp_events.interactions.0.lock(), false);
}

pub(super) fn retain_admitted(gcx: &GlobalContext, paths: &BTreeSet<String>, reset: bool) {
    let mut pending = gcx.mcp_events.interactions.0.lock();
    let old_count = pending.len();
    pending.retain(|_, entry| paths.contains(&entry.info.config_path));
    if reset || pending.len() != old_count {
        publish(gcx, &pending, true);
    }
}

pub fn server_name_from_config_path(config_path: &str) -> String {
    let stem = std::path::Path::new(config_path)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| config_path.to_string());
    for prefix in ["mcp_http_", "mcp_sse_", "mcp_stdio_", "mcp_"] {
        if let Some(rest) = stem.strip_prefix(prefix) {
            if !rest.is_empty() {
                return rest.to_string();
            }
        }
    }
    stem
}

pub(crate) async fn create_mcp_interaction(
    gcx: &Arc<GlobalContext>,
    config_path: &str,
    kind: MCPInteractionKind,
) -> Option<(String, InteractionReceiver)> {
    let id = Uuid::new_v4().to_string();
    let (tx, rx) = oneshot::channel();
    let created = now_ms();
    let info = MCPInteractionInfo {
        id: id.clone(),
        config_path: config_path.to_string(),
        server_name: server_name_from_config_path(config_path),
        kind,
        created_at_ms: created,
        timeout_at_ms: created + (MCP_INTERACTION_TIMEOUT_SECS as i64) * 1000,
    };
    if serde_json::to_vec(&info).ok()?.len() > MAX_INTERACTION_BYTES {
        return None;
    }
    with_admitted_path(gcx, config_path, || {
        let mut pending = gcx.mcp_events.interactions.0.lock();
        if pending.len() >= MAX_PENDING {
            return None;
        }
        pending.insert(
            id.clone(),
            PendingInteraction {
                info,
                responder: tx,
            },
        );
        publish(gcx, &pending, false);
        Some((
            id.clone(),
            InteractionReceiver {
                gcx: Arc::downgrade(gcx),
                id,
                rx,
            },
        ))
    })
    .flatten()
}

pub(crate) async fn respond_mcp_interaction(
    gcx: &GlobalContext,
    id: &str,
    response: MCPInteractionResponse,
) -> Result<(), String> {
    let missing = || "No pending MCP interaction".to_string();
    let path = pending_path(gcx, id).ok_or_else(missing)?;
    with_admitted_path(gcx, &path, || {
        let mut pending = gcx.mcp_events.interactions.0.lock();
        let entry = pending.remove(id).ok_or_else(missing)?;
        publish(gcx, &pending, false);
        if entry.info.timeout_at_ms <= now_ms() {
            return Err("Interaction is no longer awaited".to_string());
        }
        entry
            .responder
            .send(response)
            .map_err(|_| "Interaction is no longer awaited".to_string())
    })
    .ok_or_else(missing)?
}

fn pending_path(gcx: &GlobalContext, id: &str) -> Option<String> {
    gcx.mcp_events
        .interactions
        .0
        .lock()
        .get(id)
        .map(|entry| entry.info.config_path.clone())
}

pub(crate) fn mcp_interaction_detail(gcx: &GlobalContext, id: &str) -> Option<MCPInteractionInfo> {
    let path = pending_path(gcx, id)?;
    with_admitted_path(gcx, &path, || {
        gcx.mcp_events
            .interactions
            .0
            .lock()
            .get(id)
            .filter(|entry| entry.info.timeout_at_ms > now_ms())
            .map(|entry| entry.info.clone())
    })
    .flatten()
}

pub(crate) async fn list_mcp_interactions(gcx: &GlobalContext) -> Vec<MCPInteractionInfo> {
    let now = now_ms();
    let mut infos: Vec<_> = gcx
        .mcp_events
        .interactions
        .0
        .lock()
        .values()
        .filter(|entry| entry.info.timeout_at_ms > now)
        .map(|entry| entry.info.clone())
        .collect();
    infos.retain(|info| super::event_state::path_is_admitted(gcx, &info.config_path));
    infos.sort_by(|a, b| (a.created_at_ms, &a.id).cmp(&(b.created_at_ms, &b.id)));
    infos
}

pub(crate) fn cancel_mcp_interactions_for_config(gcx: &GlobalContext, config_path: &str) {
    let mut pending = gcx.mcp_events.interactions.0.lock();
    let previous = pending.len();
    pending.retain(|_, entry| entry.info.config_path != config_path);
    if pending.len() != previous {
        publish(gcx, &pending, false);
    }
}

pub(super) async fn wait_for_mcp_interaction_response(
    receiver: InteractionReceiver,
    timeout_secs: u64,
) -> MCPInteractionResponse {
    if let Ok(Ok(response)) =
        tokio::time::timeout(Duration::from_secs(timeout_secs), receiver.receive()).await
    {
        return response;
    }
    MCPInteractionResponse {
        action: "decline".into(),
        content: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_interaction_respond_roundtrip() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        super::super::event_state::admit_test_mcp_paths(&gcx, &["/tmp/mcp_test_roundtrip.yaml"]);
        let (id, rx) = create_mcp_interaction(
            &gcx,
            "/tmp/mcp_test_roundtrip.yaml",
            MCPInteractionKind::Elicitation {
                message: "Enter token".to_string(),
                requested_schema: Some(serde_json::json!({"type": "object"})),
                url: None,
                elicitation_id: None,
            },
        )
        .await
        .unwrap();

        let listed = list_mcp_interactions(&gcx).await;
        assert!(listed.iter().any(|i| i.id == id));

        respond_mcp_interaction(
            &gcx,
            &id,
            MCPInteractionResponse {
                action: "accept".to_string(),
                content: Some(serde_json::json!({"token": "abc"})),
            },
        )
        .await
        .unwrap();

        let response = wait_for_mcp_interaction_response(rx, 5).await;
        assert_eq!(response.action, "accept");
        assert_eq!(response.content, Some(serde_json::json!({"token": "abc"})));

        assert!(!list_mcp_interactions(&gcx).await.iter().any(|i| i.id == id));
        assert!(
            respond_mcp_interaction(&gcx, &id, MCPInteractionResponse::default())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn test_interaction_timeout_declines_and_cleans_up() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        super::super::event_state::admit_test_mcp_paths(&gcx, &["/tmp/mcp_test_timeout.yaml"]);
        let (id, rx) = create_mcp_interaction(
            &gcx,
            "/tmp/mcp_test_timeout.yaml",
            MCPInteractionKind::SamplingApproval {
                message_count: 2,
                max_tokens: 100,
                preview: "hi".to_string(),
            },
        )
        .await
        .unwrap();
        let response = wait_for_mcp_interaction_response(rx, 0).await;
        assert_eq!(response.action, "decline");
        assert!(!list_mcp_interactions(&gcx).await.iter().any(|i| i.id == id));
    }

    #[tokio::test]
    async fn test_cancel_for_config_drops_and_declines() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        super::super::event_state::admit_test_mcp_paths(&gcx, &["/tmp/mcp_test_cancel.yaml"]);
        let (id, rx) = create_mcp_interaction(
            &gcx,
            "/tmp/mcp_test_cancel.yaml",
            MCPInteractionKind::Elicitation {
                message: "q".to_string(),
                requested_schema: None,
                url: None,
                elicitation_id: None,
            },
        )
        .await
        .unwrap();
        cancel_mcp_interactions_for_config(&gcx, "/tmp/mcp_test_cancel.yaml");
        assert!(!list_mcp_interactions(&gcx).await.iter().any(|i| i.id == id));
        let response = wait_for_mcp_interaction_response(rx, 5).await;
        assert_eq!(response.action, "decline");
    }
}
