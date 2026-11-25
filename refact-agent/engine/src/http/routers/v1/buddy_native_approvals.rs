use axum::extract::{Path, State};
use hyper::StatusCode;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::OnceLock;

use crate::{app_state::AppState, chat::types::ChatSession, custom_error::ScratchError};

pub(crate) fn native_engine_identity() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

pub(crate) fn source_version(session: &ChatSession, root: &str) -> String {
    let source = serde_json::json!([
        root,
        native_engine_identity(),
        session.chat_id,
        session.created_at,
        session.runtime.state,
        session.runtime.paused,
        session.runtime.pause_reasons,
        session.runtime.accepted_tool_ids,
        session.runtime.paused_message_index,
        session
            .pending_browser_message
            .as_ref()
            .map(|p| &p.pending_message_id),
        session.closed,
        format!(
            "{:?}",
            session
                .confirmation_paused_at
                .as_ref()
                .map(|(instant, _)| instant)
        ),
        session
            .messages
            .iter()
            .filter(|message| message
                .tool_calls
                .as_ref()
                .is_some_and(|calls| calls.iter().any(|call| session
                    .runtime
                    .pause_reasons
                    .iter()
                    .any(|reason| reason.tool_call_id == call.id))))
            .map(|message| (&message.message_id, &message.tool_calls))
            .collect::<Vec<_>>()
    ]);
    format!("{:x}", Sha256::digest(source.to_string().as_bytes()))
}

pub(crate) fn validate_native_approval(
    session: &ChatSession,
    root: &str,
    engine_identity: &str,
    version: &str,
) -> Result<(), String> {
    if crate::coordination::scope::session_source_root(session).is_none_or(|source| {
        !super::buddy_decisions::same_native_project_root(&source, std::path::Path::new(root))
    }) || session.closed
        || engine_identity != native_engine_identity()
        || version != source_version(session, root)
    {
        return Err("Native approval source changed; refresh before responding".into());
    }
    Ok(())
}

pub(crate) fn request_identity(session: &ChatSession, target: &str) -> String {
    crate::buddy::decision_receipts::digest(&serde_json::json!([
        session.chat_id,
        session.created_at,
        target,
        session
            .messages
            .iter()
            .flat_map(|m| m
                .tool_calls
                .iter()
                .flatten()
                .filter(|call| call.id == target)
                .map(move |call| (&m.message_id, call)))
            .collect::<Vec<_>>()
    ]))
}

#[derive(Serialize)]
pub struct NativeApprovalSession {
    chat_id: String,
    source_version: String,
    tools: Vec<refact_chat_api::PauseReason>,
    browser_request_id: Option<String>,
    warnings: Vec<&'static str>,
}

#[derive(Serialize)]
pub struct NativeApprovalsSnapshot {
    status: &'static str,
    project_root: String,
    engine_identity: String,
    coverage: &'static str,
    truncated: bool,
    warnings: Vec<&'static str>,
    sessions: Vec<NativeApprovalSession>,
    receipts: Vec<crate::buddy::decision_receipts::DecisionReceipt>,
}


/// Retain up to 200 loaded sessions, 100 tool reasons per session, and 64 recent
/// receipts, sharing a 192 KiB encoded row budget.
pub(crate) async fn build_approvals(app: &AppState, root: &str) -> NativeApprovalsSnapshot {
    let mut snapshot = NativeApprovalsSnapshot {
        status: if root.is_empty() { "unavailable" } else { "ready" },
        project_root: root.into(),
        engine_identity: native_engine_identity().into(),
        coverage: "loaded_native_sessions",
        truncated: false,
        warnings: Vec::new(),
        sessions: Vec::new(),
        receipts: Vec::new(),
    };
    if root.is_empty() { return snapshot; }
    let loaded = super::buddy_decisions::loaded_sessions(app).await;
    let filter = crate::buddy::attribution::BuddyRootFilter::new(
        app.gcx.clone(),
        std::path::Path::new(root),
    )
    .await;
    let mut scanned = 0;
    let mut bytes = 0;
    let mut receipts = std::collections::BTreeMap::new();
    for (chat_id, session) in loaded {
        use super::buddy_decisions::NativeRow;
        let session = match super::buddy_decisions::next_native_row(
            app,
            &filter,
            &chat_id,
            &session,
            scanned,
            200,
            std::time::Duration::ZERO,
        )
        .await {
            Ok(NativeRow::Take(session)) => session,
            Ok(NativeRow::Skip) => continue,
            Ok(NativeRow::More) => { snapshot.truncated = true; break; }
            Err(()) => {
                snapshot.status = "busy";
                snapshot.sessions.clear();
                return snapshot;
            }
        };
        scanned += 1;
        for receipt in crate::buddy::decision_receipts::recent_visible(&session, root, native_engine_identity()) {
            let key = (receipt.version, receipt.chat_id.clone(), receipt.client_request_id.clone());
            if receipts.len() == 64 {
                snapshot.truncated = true;
                if receipts.first_key_value().is_some_and(|(oldest, _)| *oldest >= key) { continue; }
                receipts.pop_first();
            }
            receipts.insert(key, receipt);
        }
        if session.closed { continue; }
        let mut warnings = Vec::new();
        if session.trajectory_save_error.is_some() {
            warnings.push("native_storage_error");
        }
        if session.runtime.error.is_some() {
            warnings.push("native_runtime_error");
        }
        if session.provider_usage_stale {
            warnings.push("provider_usage_stale");
        }
        let tools: Vec<_> = if session.runtime.state == refact_chat_api::SessionState::Paused {
            session
                .runtime
                .pause_reasons
                .iter()
                .filter(|reason| {
                    reason.reason_type == "confirmation"
                        && !session
                            .runtime
                            .accepted_tool_ids
                            .contains(&reason.tool_call_id)
                })
                .take(101)
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        let tools = tools.into_iter().filter(|tool| {
            let fits = serde_json::to_vec(tool).is_ok_and(|body| body.len() <= 16 * 1024);
            if !fits { snapshot.truncated = true; }
            fits
        }).collect::<Vec<_>>();
        if tools.len() > 100 { snapshot.truncated = true; }
        let row = NativeApprovalSession {
            chat_id,
            source_version: source_version(&session, root),
            tools: tools.into_iter().take(100).collect(),
            browser_request_id: session.pending_browser_message.as_ref().map(|p| p.pending_message_id.clone()),
            warnings,
        };
        if super::buddy_decisions::fits_budget(&row, &mut bytes) {
            snapshot.sessions.push(row);
        } else {
            snapshot.truncated = true;
        }
    }
    for (_, receipt) in receipts.into_iter().rev() {
        if !super::buddy_decisions::fits_budget(&receipt, &mut bytes) { snapshot.truncated = true; break; }
        snapshot.receipts.push(receipt);
    }
    snapshot
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ApprovalResponse {
    Tool {
        tool_call_id: String,
        accepted: bool,
    },
    Browser {
        pending_message_id: String,
        include_actions: bool,
        include_console: bool,
        include_network: bool,
        include_mutations: bool,
        include_screenshot: bool,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeApprovalRequest {
    project_root: String,
    engine_identity: String,
    source_version: String,
    client_request_id: String,
    response: ApprovalResponse,
    #[serde(default)]
    refusal_followup: bool,
}

fn response_command(
    session: &ChatSession,
    response: ApprovalResponse,
) -> Result<refact_chat_api::ChatCommand, String> {
    match response {
        ApprovalResponse::Tool {
            tool_call_id,
            accepted,
        } => {
            if session.runtime.state != refact_chat_api::SessionState::Paused
                || session.runtime.accepted_tool_ids.contains(&tool_call_id)
                || !session
                    .runtime
                    .pause_reasons
                    .iter()
                    .any(|r| r.reason_type == "confirmation" && r.tool_call_id == tool_call_id)
            {
                return Err(
                    "Tool approval is not pending; IDE callbacks and denials are not approvals"
                        .into(),
                );
            }
            Ok(refact_chat_api::ChatCommand::ToolDecision {
                tool_call_id,
                accepted,
            })
        }
        ApprovalResponse::Browser {
            pending_message_id,
            include_actions,
            include_console,
            include_network,
            include_mutations,
            include_screenshot,
        } => {
            if !session
                .pending_browser_message
                .as_ref()
                .is_some_and(|p| p.pending_message_id == pending_message_id)
            {
                return Err("Browser context request is no longer pending".into());
            }
            Ok(refact_chat_api::ChatCommand::BrowserContextDecision {
                pending_message_id,
                include_actions,
                include_console,
                include_network,
                include_mutations,
                include_screenshot,
                last_n_actions: None,
                last_n_console: None,
                last_n_network: None,
            })
        }
    }
}

pub async fn handle_approval_response(
    State(app): State<AppState>,
    Path(chat_id): Path<String>,
    axum::Json(request): axum::Json<NativeApprovalRequest>,
) -> Result<hyper::Response<hyper::Body>, ScratchError> {
    let root = super::buddy_decisions::decision_root(&app).await?;
    if root != request.project_root {
        return Err(ScratchError::new(
            StatusCode::CONFLICT,
            "Native project changed".into(),
        ));
    }
    if request.client_request_id.trim().is_empty() || request.client_request_id.len() > 256 {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            "Invalid request identity".into(),
        ));
    }
    let session = app
        .chat
        .sessions
        .read()
        .await
        .get(&chat_id)
        .cloned()
        .ok_or_else(|| {
            ScratchError::new(StatusCode::NOT_FOUND, "Native chat is not loaded".into())
        })?;
    let payload_hash = crate::buddy::decision_receipts::digest(
        &serde_json::to_value(&request)
            .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, e.to_string()))?,
    );
    let command = {
        let mut locked = session.lock().await;
        if crate::coordination::scope::session_source_root(&locked).is_none_or(|source| {
            !super::buddy_decisions::same_native_project_root(&source, std::path::Path::new(&root))
        }) {
            return Err(ScratchError::new(
                StatusCode::CONFLICT,
                "Native approval source project unavailable".into(),
            ));
        }
        if let Some(old) =
            crate::buddy::decision_receipts::find(&locked, &request.client_request_id)
                .map_err(|e| ScratchError::new(StatusCode::CONFLICT, e))?
        {
            if old.payload_hash != payload_hash {
                return Err(ScratchError::new(
                    StatusCode::CONFLICT,
                    "Request identity payload conflict".into(),
                ));
            }
            let outcome =
                crate::buddy::decision_receipts::visible(&locked, old, native_engine_identity());
            return Ok(hyper::Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(hyper::Body::from(
                    serde_json::to_string(&outcome).unwrap_or_default(),
                ))
                .unwrap());
        }
        let session = &mut *locked;
        if request.refusal_followup
            && !matches!(
                &request.response,
                ApprovalResponse::Tool {
                    accepted: false,
                    ..
                }
            )
        {
            return Err(ScratchError::new(
                StatusCode::BAD_REQUEST,
                "Followup requires an explicit refusal".into(),
            ));
        }
        validate_native_approval(
            &session,
            &root,
            &request.engine_identity,
            &request.source_version,
        )
        .map_err(|e| ScratchError::new(StatusCode::CONFLICT, e))?;
        let command = response_command(&session, request.response)
            .map_err(|e| ScratchError::new(StatusCode::CONFLICT, e))?;
        let target = match &command {
            refact_chat_api::ChatCommand::ToolDecision {
                tool_call_id, ..
            } => tool_call_id.as_str(),
            refact_chat_api::ChatCommand::BrowserContextDecision {
                pending_message_id,
                ..
            } => pending_message_id.as_str(),
            _ => "",
        };
        let request_identity = request_identity(session, target);
        crate::buddy::decision_receipts::reserve(
            session,
            crate::buddy::decision_receipts::DecisionReceipt {
                source_user_id: session
                    .messages
                    .iter()
                    .rev()
                    .find(|m| m.role == "user")
                    .map(|m| m.message_id.clone()),
                schema_version: 1,
                project_root: root.clone(),
                engine_identity: request.engine_identity.clone(),
                chat_id: chat_id.clone(),
                client_request_id: request.client_request_id.clone(),
                target_id: target.to_string(),
                accepted: match &command {
                    refact_chat_api::ChatCommand::ToolDecision {
                        accepted, ..
                    } => Some(*accepted),
                    _ => None,
                },
                request_identity,
                source_version: request.source_version.clone(),
                payload_hash,
                status: "queued".into(),
                followup: if request.refusal_followup {
                    "pending"
                } else {
                    "not_requested"
                }
                .into(),
                reason: None,
                message_id: None,
                decision_version: 0,
                version: 0,
            },
        )
        .map_err(|e| ScratchError::new(StatusCode::CONFLICT, e))?;
        command
    };
    let mut body = serde_json::to_value(command)
        .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    body["client_request_id"] = serde_json::json!(request.client_request_id);
    body["native_approval_guard"] = serde_json::json!({
        "project_root": root, "engine_identity": request.engine_identity, "source_version": request.source_version,
    });
    let receipt_request_id = request.client_request_id.clone();
    let result = crate::chat::handle_v1_chat_command(
        State(app.clone()),
        Path(chat_id),
        hyper::body::Bytes::from(body.to_string()),
    )
    .await;
    if result
        .as_ref()
        .map_or(true, |response| !response.status().is_success())
    {
        crate::buddy::decision_receipts::transition(
            &mut *session.lock().await,
            &receipt_request_id,
            "unknown",
            Some(
                "Native command admission was not acknowledged; not automatically replayed".into(),
            ),
        );
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn approvals_snapshot(app: &AppState) -> serde_json::Value {
        super::super::buddy_decisions::native_snapshot(app, refact_runtime_api::event_bus::Topic::BuddyApprovals).await
    }

    fn paused() -> ChatSession {
        let mut session = ChatSession::new("chat".into());
        session.work_project_root = Some("/project".into());
        session.runtime.state = refact_chat_api::SessionState::Paused;
        session
            .runtime
            .pause_reasons
            .push(refact_chat_api::PauseReason {
                reason_type: "confirmation".into(),
                tool_call_id: "tool".into(),
                tool_name: "shell".into(),
                command: "echo hello".into(),
                rule: "confirm".into(),
                integr_config_path: None,
            });
        session
    }

    #[tokio::test]
    async fn multi_root_approvals_exclude_foreign_sessions() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("own");
        let foreign = temp.path().join("foreign");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&foreign).unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            temp.path().join("cache"),
            temp.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![root.clone(), foreign.clone()];
        let app = AppState::from_gcx(gcx).await;
        let (tx, _) = tokio::sync::broadcast::channel(16);
        *app.buddy.buddy.lock().await = Some(crate::buddy::actor::BuddyService::new(
            root.clone(),
            crate::buddy::state::default_buddy_state(),
            crate::buddy::settings::BuddySettings::default(),
            vec![],
            crate::buddy::runtime_queue::RuntimeQueue::new(),
            tx,
            None,
        ));
        for (id, source) in [("own", root), ("foreign", foreign)] {
            let mut session = paused();
            session.chat_id = id.into();
            session.work_project_root = Some(source);
            session.pending_browser_message = Some(crate::chat::types::PendingBrowserMessage {
                pending_message_id: format!("{id}-browser"),
                content: serde_json::json!("message"),
                attachments: vec![],
                client_message_id: None,
                context_files: vec![],
                suppress_auto_enrichment: false,
                skill_activation_name: None,
                skill_context_msg: None,
            });
            app.chat.sessions.write().await.insert(
                id.into(),
                std::sync::Arc::new(tokio::sync::Mutex::new(session)),
            );
        }
        let snapshot = approvals_snapshot(&app).await;
        assert_eq!(snapshot["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(snapshot["sessions"][0]["chat_id"], "own");
        assert_eq!(snapshot["sessions"][0]["tools"].as_array().unwrap().len(), 1);
        assert_eq!(
            snapshot["sessions"][0]["browser_request_id"].as_str(),
            Some("own-browser")
        );
    }

    #[tokio::test]
    async fn recent_approvals_only_report_truncation_on_overflow() {
        use crate::buddy::decision_receipts::DecisionReceipt;
        use std::sync::Arc;
        use tokio::sync::Mutex;

        let temp = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            temp.path().join("cache"),
            temp.path().join("config"),
        )
        .await;
        let app = AppState::from_gcx(gcx).await;
        let root = dunce::canonicalize(temp.path()).unwrap();
        let root = root.to_str().unwrap();
        let receipt = |chat_id: &str, project_root: &str, version| {
            serde_json::to_value(DecisionReceipt {
                schema_version: 1,
                project_root: project_root.into(),
                engine_identity: native_engine_identity().into(),
                chat_id: chat_id.into(),
                client_request_id: format!("request-{version}"),
                request_identity: format!("identity-{version}"),
                target_id: "tool".into(),
                accepted: Some(false),
                source_user_id: None,
                source_version: "source-version".into(),
                payload_hash: "payload-hash".into(),
                status: "applied".into(),
                followup: "not_requested".into(),
                reason: None,
                message_id: None,
                version,
                decision_version: version,
            })
            .unwrap()
        };
        let mut base = paused();
        base.work_project_root = Some(root.into());
        base.trajectory_committed_version = 64;
        base.native_decision_receipts = (1..=64).map(|v| receipt("chat", root, v)).collect();
        base.native_decision_receipts
            .push(receipt("chat", "foreign-root", 66));
        app.chat
            .sessions
            .write()
            .await
            .insert("chat".into(), Arc::new(Mutex::new(base)));

        for (extra, expected) in [(None, 1_u64..=64), (Some(0), 1..=64), (Some(65), 2..=65)] {
            if let Some(version) = extra {
                let mut overflow = ChatSession::new("overflow".into());
                overflow.work_project_root = Some(root.into());
                overflow.trajectory_committed_version = version;
                overflow
                    .native_decision_receipts
                    .push(receipt("overflow", root, version));
                app.chat
                    .sessions
                    .write()
                    .await
                    .insert("overflow".into(), Arc::new(Mutex::new(overflow)));
            }

            let snapshot = build_approvals(&app, root).await;
            assert_eq!(snapshot.status, "ready");
            assert_eq!(snapshot.truncated, extra.is_some(), "extra: {extra:?}");
            let versions: Vec<_> = snapshot.receipts.iter().map(|row| row.version).collect();
            assert_eq!(versions, expected.rev().collect::<Vec<_>>());
        }
    }

    #[test]
    fn stale_root_engine_version_and_cross_client_state_never_consume() {
        let mut session = paused();
        let workspace = tempfile::tempdir().unwrap();
        let foreign = tempfile::tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let root = root.to_str().unwrap();
        let foreign = foreign.path().to_str().unwrap();
        session.work_project_root = Some(root.into());
        let version = source_version(&session, root);
        assert!(
            validate_native_approval(&session, root, native_engine_identity(), &version).is_ok()
        );
        assert!(
            validate_native_approval(&session, foreign, native_engine_identity(), &version)
                .is_err()
        );
        assert!(validate_native_approval(&session, root, "old-engine", &version).is_err());
        assert!(
            validate_native_approval(&session, root, native_engine_identity(), "old-version")
                .is_err()
        );
        assert!(response_command(
            &session,
            ApprovalResponse::Tool {
                tool_call_id: "wrong".into(),
                accepted: true
            }
        )
        .is_err());
        assert_eq!(session.runtime.pause_reasons.len(), 1);
        session.runtime.accepted_tool_ids.push("tool".into());
        assert!(
            validate_native_approval(&session, root, native_engine_identity(), &version).is_err()
        );
        assert_eq!(session.runtime.pause_reasons.len(), 1);
    }

    #[tokio::test]
    async fn queue_acceptance_preserves_pending_and_forwards_native_guard() {
        let root = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            root.path().join("cache"),
            root.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.path().to_path_buf()];
        let app = AppState::from_gcx(gcx).await;
        let root = dunce::canonicalize(root.path())
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mut paused = paused();
        let mut alias = std::ffi::OsString::from(&root);
        alias.push(format!("{}.", std::path::MAIN_SEPARATOR));
        let alias = std::path::PathBuf::from(alias);
        assert_ne!(alias.as_os_str(), std::path::Path::new(&root).as_os_str());
        assert_eq!(
            dunce::canonicalize(&alias).unwrap(),
            std::path::PathBuf::from(&root)
        );
        paused.work_project_root = Some(alias.clone());
        let session = std::sync::Arc::new(tokio::sync::Mutex::new(paused));
        session
            .lock()
            .await
            .queue_processor_running
            .store(true, std::sync::atomic::Ordering::SeqCst);
        app.chat
            .sessions
            .write()
            .await
            .insert("chat".into(), session.clone());
        let snapshot = approvals_snapshot(&app).await;
        assert_eq!(snapshot["coverage"], "loaded_native_sessions");
        assert_eq!(snapshot["sessions"][0]["tools"].as_array().unwrap().len(), 1);
        let root = snapshot["project_root"].as_str().unwrap().to_owned();
        {
            let live = session.lock().await;
            let engine = snapshot["engine_identity"].as_str().unwrap();
            let version = snapshot["sessions"][0]["source_version"].as_str().unwrap();
            assert!(validate_native_approval(&live, &root, engine, version).is_ok());
            assert!(validate_native_approval(&live, &root, engine, "stale").is_err());
            assert!(validate_native_approval(&live, "/foreign", engine, version).is_err());
            assert!(validate_native_approval(&live, &root, "foreign-engine", version).is_err());
        }
        for (project_root, tool_call_id, version) in [
            (
                "/wrong".to_string(),
                "tool",
                snapshot["sessions"][0]["source_version"].as_str().unwrap().to_owned(),
            ),
            (
                root.clone(),
                "wrong",
                snapshot["sessions"][0]["source_version"].as_str().unwrap().to_owned(),
            ),
            (root.clone(), "tool", "old".into()),
        ] {
            assert!(handle_approval_response(
                State(app.clone()),
                Path("chat".into()),
                axum::Json(NativeApprovalRequest {
                    project_root,
                    engine_identity: snapshot["engine_identity"].as_str().unwrap().to_owned(),
                    source_version: version,
                    client_request_id: "invalid".into(),
                    refusal_followup: false,
                    response: ApprovalResponse::Tool {
                        tool_call_id: tool_call_id.into(),
                        accepted: true
                    },
                })
            )
            .await
            .is_err());
        }
        assert!(session.lock().await.command_queue.is_empty());
        let foreign = tempfile::tempdir().unwrap();
        let deleted = tempfile::tempdir().unwrap();
        let unavailable = deleted.path().to_path_buf();
        deleted.close().unwrap();
        let file = tempfile::NamedTempFile::new().unwrap();
        for source in [
            Some(foreign.path().to_path_buf()),
            Some(unavailable),
            Some(file.path().to_path_buf()),
            None,
        ] {
            session.lock().await.work_project_root = source;
            let error = handle_approval_response(
                State(app.clone()),
                Path("chat".into()),
                axum::Json(NativeApprovalRequest {
                    project_root: root.clone(),
                    engine_identity: snapshot["engine_identity"].as_str().unwrap().to_owned(),
                    source_version: snapshot["sessions"][0]["source_version"].as_str().unwrap().to_owned(),
                    client_request_id: "unavailable-source".into(),
                    refusal_followup: false,
                    response: ApprovalResponse::Tool {
                        tool_call_id: "tool".into(),
                        accepted: false,
                    },
                }),
            )
            .await
            .unwrap_err();
            assert_eq!(error.status_code, StatusCode::CONFLICT);
            assert_eq!(error.message, "Native approval source project unavailable");
            let locked = session.lock().await;
            assert!(locked.command_queue.is_empty());
            assert_eq!(locked.runtime.pause_reasons.len(), 1);
            assert_eq!(locked.runtime.pause_reasons[0].tool_call_id, "tool");
            assert!(locked.runtime.accepted_tool_ids.is_empty());
            assert!(locked.native_decision_receipts.is_empty());
        }
        session.lock().await.work_project_root = Some(alias);
        let request = serde_json::to_value(NativeApprovalRequest {
            project_root: root.clone(),
            engine_identity: snapshot["engine_identity"].as_str().unwrap().to_owned(),
            source_version: snapshot["sessions"][0]["source_version"].as_str().unwrap().to_owned(),
            client_request_id: "queued".into(),
            refusal_followup: false,
            response: ApprovalResponse::Tool {
                tool_call_id: "tool".into(),
                accepted: false,
            },
        })
        .unwrap();
        let payload_hash = crate::buddy::decision_receipts::digest(&request);
        let target_identity = request_identity(&*session.lock().await, "tool");
        let result = handle_approval_response(
            State(app.clone()),
            Path("chat".into()),
            axum::Json(NativeApprovalRequest {
                project_root: root.clone(),
                engine_identity: snapshot["engine_identity"].as_str().unwrap().to_owned(),
                source_version: snapshot["sessions"][0]["source_version"].as_str().unwrap().to_owned(),
                client_request_id: "queued".into(),
                refusal_followup: false,
                response: ApprovalResponse::Tool {
                    tool_call_id: "tool".into(),
                    accepted: false,
                },
            }),
        )
        .await
        .unwrap();
        assert_eq!(result.status(), StatusCode::ACCEPTED);
        let replay = handle_approval_response(
            State(app.clone()),
            Path("chat".into()),
            axum::Json(serde_json::from_value(request).unwrap()),
        )
        .await
        .unwrap();
        assert_eq!(replay.status(), StatusCode::OK);
        let replay: serde_json::Value =
            serde_json::from_slice(&hyper::body::to_bytes(replay.into_body()).await.unwrap())
                .unwrap();
        let mut probe = crate::event_bus::buddy::common::test_support::Probe::open(&app.gcx, "receipt-test").await;
        probe.subscribe(&app.gcx, &[refact_runtime_api::event_bus::Topic::BuddyApprovals]).await.unwrap();
        let outcome: crate::buddy::decision_receipts::DecisionReceipt = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let frame = probe.next_data().await;
                if let Some(receipt) = frame.payload["receipts"].as_array().and_then(|rows| rows.iter().find(|row| row["client_request_id"] == "queued")) {
                    break serde_json::from_value(receipt.clone()).unwrap();
                }
            }
        }).await.unwrap();
        assert_eq!(outcome.project_root, root);
        assert_eq!(outcome.engine_identity, snapshot["engine_identity"]);
        assert_eq!(outcome.source_version, snapshot["sessions"][0]["source_version"]);
        assert_eq!(outcome.payload_hash, payload_hash);
        assert_eq!(outcome.request_identity, target_identity);
        assert_eq!(outcome.client_request_id, "queued");
        assert_eq!(outcome.target_id, "tool");
        assert_eq!(outcome.accepted, Some(false));
        assert_eq!(outcome.status, "queued");
        assert_eq!(replay, serde_json::to_value(&outcome).unwrap());
        let mut session = session.lock().await;
        assert_eq!(session.runtime.pause_reasons.len(), 1);
        assert_eq!(session.command_queue.len(), 1);
        assert_eq!(session.native_decision_receipts.len(), 1);
        let receipt = crate::buddy::decision_receipts::find(&session, "queued")
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::to_value(receipt).unwrap(),
            serde_json::to_value(outcome).unwrap()
        );
        let queued = session.command_queue.pop_front().unwrap();
        let wire = serde_json::to_value(&queued).unwrap();
        assert_eq!(wire["native_approval_guard"]["project_root"], root);
        assert_eq!(
            wire["native_approval_guard"]["engine_identity"],
            snapshot["engine_identity"]
        );
        assert_eq!(
            wire["native_approval_guard"]["source_version"],
            snapshot["sessions"][0]["source_version"]
        );
        assert_eq!(queued.client_request_id, "queued");
        assert!(matches!(
            &queued.command,
            refact_chat_api::ChatCommand::ToolDecision { tool_call_id, accepted: false }
                if tool_call_id == "tool"
        ));
        assert!(matches!(
            queued.command,
            refact_chat_api::ChatCommand::ToolDecision {
                accepted: false,
                ..
            }
        ));
        session
            .queue_processor_running
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    #[test]
    fn browser_selection_is_typed_and_stale_responses_leave_request_available() {
        let mut session = paused();
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let root = root.to_str().unwrap();
        session.work_project_root = Some(root.into());
        session.pending_browser_message = Some(crate::chat::types::PendingBrowserMessage {
            pending_message_id: "current".into(),
            content: serde_json::json!("message"),
            attachments: vec![],
            client_message_id: None,
            context_files: vec![],
            suppress_auto_enrichment: false,
            skill_activation_name: None,
            skill_context_msg: None,
        });
        let response = |id: &str| ApprovalResponse::Browser {
            pending_message_id: id.into(),
            include_actions: false,
            include_console: false,
            include_network: false,
            include_mutations: false,
            include_screenshot: true,
        };
        assert!(response_command(&session, response("stale")).is_err());
        assert_eq!(
            session
                .pending_browser_message
                .as_ref()
                .unwrap()
                .pending_message_id,
            "current"
        );
        let command = response_command(&session, response("current")).unwrap();
        assert!(matches!(
            command,
            refact_chat_api::ChatCommand::BrowserContextDecision {
                include_actions: false,
                include_console: false,
                include_network: false,
                include_mutations: false,
                include_screenshot: true,
                ..
            }
        ));
        assert_eq!(
            session
                .pending_browser_message
                .as_ref()
                .unwrap()
                .pending_message_id,
            "current"
        );
        let version = source_version(&session, root);
        assert!(
            validate_native_approval(&session, root, native_engine_identity(), &version).is_ok()
        );
        session.pending_browser_message = None;
        assert!(
            validate_native_approval(&session, root, native_engine_identity(), &version).is_err()
        );
        assert!(
            serde_json::from_value::<ApprovalResponse>(serde_json::json!({
                "kind": "browser", "pending_message_id": "current"
            }))
            .is_err()
        );
    }

    #[test]
    fn unknown_denial_and_ide_states_are_not_permission() {
        let mut session = paused();
        for reason in ["denial", "ide_callback", "unknown"] {
            session.runtime.pause_reasons[0].reason_type = reason.into();
            assert!(response_command(
                &session,
                ApprovalResponse::Tool {
                    tool_call_id: "tool".into(),
                    accepted: true
                }
            )
            .is_err());
        }
        session.runtime.pause_reasons[0].reason_type = "confirmation".into();
        session.runtime.state = refact_chat_api::SessionState::WaitingIde;
        assert!(response_command(
            &session,
            ApprovalResponse::Tool {
                tool_call_id: "tool".into(),
                accepted: true
            }
        )
        .is_err());
    }
}
