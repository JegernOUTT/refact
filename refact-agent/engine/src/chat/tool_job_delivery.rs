//! One runtime-owned completion bridge. Results remain native messages, never parsed as JSON.
use std::sync::Arc;

use crate::privacy::filename_filter::{check_paths, context_file_paths, PathCheckError};
use crate::app_state::AppState;
use crate::call_validation::{ChatContent, ChatMessage};
use crate::privacy::classification_cache::ClearanceStamp;
use crate::tool_jobs::{JobReceipt, JobSnapshot, JobStatus};

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::time::Duration;

    // Current-thread tests install per-invocation hooks; no process-global hook
    // can intercept another test or a completion bridge on a different thread.
    type LandingHook = Box<dyn FnMut(&str, &super::super::types::ChatSession)>;
    thread_local! {
        static LANDING_HOOK: RefCell<Option<LandingHook>> = RefCell::new(None);
        static BEFORE_FINAL_AUDIT: RefCell<Option<Box<dyn FnOnce() + Send>>> = RefCell::new(None);
        static LOSE_LANDING_ACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        static BRIDGE_SCAN_DONE: RefCell<Option<Arc<tokio::sync::Notify>>> = RefCell::new(None);
        static BEFORE_BRIDGE_OWNER_CHECK: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
    }
    struct HookReset;
    impl Drop for HookReset {
        fn drop(&mut self) {
            LANDING_HOOK.with(|hook| *hook.borrow_mut() = None);
            BEFORE_FINAL_AUDIT.with(|hook| *hook.borrow_mut() = None);
            BRIDGE_SCAN_DONE.with(|hook| *hook.borrow_mut() = None);
            BEFORE_BRIDGE_OWNER_CHECK.with(|hook| *hook.borrow_mut() = None);
            LOSE_LANDING_ACK.with(|lose| lose.set(false));
        }
    }
    pub(super) fn landing_hook(stage: &str, session: &super::super::types::ChatSession) {
        LANDING_HOOK.with(|hook| {
            if let Some(hook) = hook.borrow_mut().as_mut() {
                hook(stage, session);
            }
        });
    }

    pub(super) fn before_final_audit() -> Option<Box<dyn FnOnce() + Send>> {
        BEFORE_FINAL_AUDIT.with(|hook| hook.borrow_mut().take())
    }

    pub(super) fn lose_landing_ack() -> bool {
        LOSE_LANDING_ACK.with(|lose| lose.replace(false))
    }

    pub(super) fn bridge_scan_done() {
        BRIDGE_SCAN_DONE.with(|hook| {
            if let Some(done) = hook.borrow().as_ref() {
                done.notify_one();
            }
        });
    }

    pub(super) fn before_bridge_owner_check() {
        let hook = BEFORE_BRIDGE_OWNER_CHECK.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    #[test]
    fn a_receipt_tells_the_model_the_result_comes_by_itself() {
        let receipt = JobReceipt {
            job_id: "job-1".into(),
            binding: crate::tool_jobs::JobBinding {
                scope_keys: vec![],
                chat_id: "chat".into(),
                tool_call_id: "call-1".into(),
                tool_name: "python".into(),
                model: "model".into(),
                turn_id: "turn".into(),
            },
            status: JobStatus::Accepted,
            result_url: String::new(),
            cancel_url: String::new(),
        };
        let message = receipt_message(&receipt);
        assert_eq!(
            message.content.content_text_only(),
            "Accepted background tool job job-1; execution is not complete. The result will arrive automatically in this chat and start your next turn, so do not poll for it and do not replay the invocation."
        );
        assert_eq!(message.tool_call_id, "call-1");
        assert_eq!(message.tool_failed, None);
    }

    pub(crate) async fn policy_race_fixture(
        chat_id: &str,
    ) -> (
        tempfile::TempDir,
        AppState,
        Arc<tokio::sync::Mutex<super::super::types::ChatSession>>,
        JobReceipt,
    ) {
        policy_fixture(chat_id).await
    }

    /// An engine over `temp` whose `agent` mode lists `cat`; a second call is a
    /// fresh engine on the same stored chats.
    async fn app_in(temp: &tempfile::TempDir) -> AppState {
        let root = temp.path().join("workspace");
        std::fs::create_dir_all(&root).unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            temp.path().join("cache"),
            temp.path().join("config"),
        )
        .await;
        crate::yaml_configs::project_configs_bootstrap::global_configs_try_create_all(
            &gcx.config_dir,
        )
        .await
        .unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.defaults.chat_default_model = "model".into();
        caps.chat_models.insert(
            "model".into(),
            Arc::new(crate::caps::ChatModelRecord {
                base: crate::caps::BaseModelRecord {
                    id: "model".into(),
                    ..Default::default()
                },
                supports_tools: true,
                supports_agent: true,
                ..Default::default()
            }),
        );
        {
            crate::global_context::tests::install_stamped_caps(
                &gcx,
                Arc::new(caps),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
            )
            .await;
        }
        AppState::from_gcx(gcx).await
    }

    async fn policy_fixture(
        chat_id: &str,
    ) -> (
        tempfile::TempDir,
        AppState,
        Arc<tokio::sync::Mutex<super::super::types::ChatSession>>,
        JobReceipt,
    ) {
        policy_fixture_with_path(chat_id, false).await
    }

    async fn policy_fixture_with_path(
        chat_id: &str,
        include_path: bool,
    ) -> (
        tempfile::TempDir,
        AppState,
        Arc<tokio::sync::Mutex<super::super::types::ChatSession>>,
        JobReceipt,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let app = app_in(&temp).await;
        let root = temp.path().join("workspace");
        let context_files = if include_path {
            let path = root.join("readme.txt");
            std::fs::write(&path, "context fixture").unwrap();
            vec![serde_json::from_value(serde_json::json!({
                "file_name": path.to_string_lossy(),
                "file_content": "context fixture",
            }))
            .unwrap()]
        } else {
            vec![]
        };
        let mut session = super::super::types::ChatSession::new(chat_id.into());
        session.thread.mode = "agent".into();
        session.thread.model = "model".into();
        session.work_project_root = Some(root);
        let session = Arc::new(tokio::sync::Mutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.into(), session.clone());
        let receipt = app
            .runtime
            .tool_jobs
            .submit_background(
                crate::tool_jobs::JobBinding {
                    scope_keys: vec![],
                    chat_id: chat_id.into(),
                    tool_call_id: "call".into(),
                    tool_name: "cat".into(),
                    model: "model".into(),
                    turn_id: "turn".into(),
                },
                |_| async move {
                    (
                        JobStatus::Succeeded,
                        crate::tool_jobs::JobResult {
                            had_corrections: false,
                            messages: vec![ChatMessage::new(
                                "tool".into(),
                                "native race result".into(),
                            )],
                            context_files,
                        },
                    )
                },
            )
            .await
            .unwrap();
        let snapshot = app
            .runtime
            .tool_jobs
            .wait_terminal(chat_id, &receipt.job_id)
            .await
            .unwrap();
        let mut pending = super::super::types::PendingDelivery::with_id(
            format!("tool_job:{}:{}", receipt.job_id, snapshot.revision),
            vec![],
            super::super::types::PushMode::Append,
            "tool_job.completed",
            false,
        );
        pending.deferred_job = Some(refact_core::chat_types::DeferredJobRef {
            job_id: receipt.job_id.clone(),
            revision: snapshot.revision,
            chat_id: chat_id.into(),
            tool_call_id: "call".into(),
            tool_name: "cat".into(),
            model: "model".into(),
            turn_id: "turn".into(),
        });
        session.lock().await.enqueue_delivery(pending).unwrap();
        // A successful initial clearance prevents an early return from making
        // either race test vacuously pass.
        checked_snapshot(&app, chat_id, &receipt.job_id)
            .await
            .unwrap();
        (temp, app, session, receipt)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shipping_bridge_lands_retained_result_and_repairs_lost_ack_without_submission() {
        for (chat, use_default_model, lost_ack) in [
            ("startup-retained", false, false),
            ("startup-default-model", true, false),
            ("startup-lost-ack", false, true),
        ] {
            let (_temp, app, session, receipt) = policy_fixture(chat).await;
            let snapshot = app.runtime.tool_jobs.get(chat, &receipt.job_id).unwrap();
            let delivery_id = format!("tool_job:{}:{}", receipt.job_id, snapshot.revision);
            {
                let mut session = session.lock().await;
                // The pre-restart chat has only its accepted receipt, not an
                // already-enqueued completion hint.
                session.pending_deliveries.clear();
                if use_default_model {
                    session.thread.model.clear();
                }
                session.add_message(receipt_message(&receipt));
            }
            if lost_ack {
                let mut pending = super::super::types::PendingDelivery::with_id(
                    delivery_id.clone(),
                    vec![],
                    super::super::types::PushMode::Append,
                    "tool_job.completed",
                    false,
                );
                pending.deferred_job = Some(refact_core::chat_types::DeferredJobRef {
                    job_id: receipt.job_id.clone(),
                    revision: snapshot.revision,
                    chat_id: chat.into(),
                    tool_call_id: "call".into(),
                    tool_name: "cat".into(),
                    model: "model".into(),
                    turn_id: "turn".into(),
                });
                session.lock().await.enqueue_delivery(pending).unwrap();
                // Model process loss precisely after the real append and its
                // required save, before the runtime's durable ACK.
                LOSE_LANDING_ACK.with(|lose| lose.set(true));
                land_deferred_jobs(&app, &session).await;
                assert!(!LOSE_LANDING_ACK.with(|lose| lose.get()));
                assert!(session
                    .lock()
                    .await
                    .delivered_delivery_ids
                    .contains(&delivery_id));
            }
            crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
            assert_eq!(app.runtime.tool_jobs.background_terminals().len(), 1);
            let restored = session.clone();
            assert_eq!(
                restored.lock().await.messages.len(),
                if lost_ack { 2 } else { 1 }
            );
            // Suppress model execution, not completion reconciliation. This
            // keeps the oracle local and prevents any external model request.
            restored
                .lock()
                .await
                .queue_processor_running
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let appended = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let count = appended.clone();
            let _reset = HookReset;
            LANDING_HOOK.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move |stage, _| {
                    if stage == "appended" {
                        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                }))
            });
            // This is the shipping startup entry point. No submit, explicit
            // ensure_bridge, or manual landing call occurs during recovery.
            let scan_done = Arc::new(tokio::sync::Notify::new());
            BRIDGE_SCAN_DONE.with(|hook| *hook.borrow_mut() = Some(scan_done.clone()));
            super::super::session_runtime::start_session_cleanup_task(app.clone());
            tokio::time::timeout(Duration::from_secs(10), scan_done.notified())
                .await
                .expect("shipping startup must reconcile retained completion");
            assert!(app.runtime.tool_jobs.background_terminals().is_empty());
            let locked = restored.lock().await;
            assert_eq!(locked.messages.len(), 2);
            assert_eq!(
                locked.messages[1].content.content_text_only(),
                "native race result"
            );
            assert_eq!(locked.messages[1].message_id, format!("{delivery_id}:0"));
            assert!(locked.delivered_delivery_ids.contains(&delivery_id));
            assert!(locked.pending_deliveries.is_empty());
            if !lost_ack {
                assert!(locked.delivery_wake_sources.contains("external"));
            }
            assert_eq!(
                appended.load(std::sync::atomic::Ordering::SeqCst),
                usize::from(!lost_ack)
            );
            drop(locked);
            crate::chat::trajectories::wait_live_writer_for_test(&app, &restored).await;
            let persisted =
                super::super::trajectories::load_trajectory_for_chat(app.gcx.clone(), chat)
                    .await
                    .unwrap();
            assert_eq!(
                persisted.messages.len(),
                2,
                "the accepted live append must eventually be saved"
            );
            app.runtime
                .shutdown_flag
                .store(true, std::sync::atomic::Ordering::SeqCst);
            app.runtime.tool_jobs.shutdown().await;
            assert!(!restored.lock().await.closed);
        }
    }

    async fn bridge_scan(app: &AppState) {
        let done = Arc::new(tokio::sync::Notify::new());
        BRIDGE_SCAN_DONE.with(|hook| *hook.borrow_mut() = Some(done.clone()));
        ensure_bridge(app);
        tokio::time::timeout(Duration::from_secs(10), done.notified())
            .await
            .expect("bridge scan");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn committed_job_result_and_bridge_do_not_wait_for_unrelated_map_writer() {
        let chat = "job-result-during-map-write";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        {
            let mut live = session.lock().await;
            // The real bridge must enqueue the hint, land native output, and ACK.
            live.pending_deliveries.clear();
            live.add_message(receipt_message(&receipt));
            live.queue_processor_running
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }

        let mut writer = app.chat.sessions.write().await;
        let unrelated = "unrelated-job-result-destination";
        writer.insert(
            unrelated.into(),
            Arc::new(tokio::sync::Mutex::new(
                super::super::types::ChatSession::new(unrelated.into()),
            )),
        );
        let snapshot = tokio::time::timeout(
            Duration::from_secs(10),
            checked_snapshot(&app, chat, &receipt.job_id),
        )
        .await
        .expect("unrelated writer blocked job result inspection")
        .unwrap();
        assert!(snapshot.result.is_some());

        let _reset = HookReset;
        bridge_scan(&app).await;
        drop(writer);

        let live = session.lock().await;
        assert!(live.pending_deliveries.is_empty());
        assert_eq!(live.messages.len(), 2);
        assert_eq!(
            live.messages[1].content.content_text_only(),
            "native race result"
        );
        drop(live);
        app.runtime.tool_jobs.wait_background_ack_for_test(chat, &receipt.job_id).await;
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn send_reaches_provider_while_deferred_result_audit_is_held() {
        use axum::extract::{Path, State};
        use tokio::io::AsyncWriteExt;
        use tokio::sync::oneshot;
        use tokio_util::task::AbortOnDropHandle;
        use super::super::types::{PendingDelivery, PushMode};

        let chat = "send-during-deferred-audit";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        let _reset = HookReset;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut caps = (*app.gcx.published_chat_caps.load_full().unwrap().caps).clone();
        let model = Arc::make_mut(caps.chat_models.get_mut("model").unwrap());
        model.base.name = "deferred-audit-fixture".into();
        model.base.endpoint = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        model.base.wire_format = crate::llm::WireFormat::OpenaiChatCompletions;
        model.base.tokenizer = "fake".into();
        model.base.n_ctx = 131_072;
        crate::global_context::tests::install_stamped_caps(
            &app.gcx,
            Arc::new(caps),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_secs(),
        )
        .await;
        {
            let mut live = session.lock().await;
            live.thread.include_project_info = false;
            live.thread.auto_enrichment_enabled = Some(false);
            live.add_message(ChatMessage::new(
                "system".into(),
                "fixture instructions".into(),
            ));
            assert!(live.start_stream().is_some());
            live.enqueue_delivery(PendingDelivery::with_id(
                "ordinary-fixture-delivery",
                vec![ChatMessage::new(
                    "plain_text".into(),
                    "ordinary fixture delivery".into(),
                )],
                PushMode::Append,
                "fixture",
                false,
            ))
            .unwrap();
        }
        bridge_scan(&app).await;
        {
            let mut live = session.lock().await;
            live.finish_stream(None);
            assert_eq!(live.pending_deliveries.len(), 2);
        }

        let (audit_entered, audit_ready) = oneshot::channel();
        let (release_audit, audit_release) = std::sync::mpsc::channel();
        BEFORE_FINAL_AUDIT.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                let _ = audit_entered.send(());
                let _ = audit_release.recv();
            }));
        });
        let (sent, wire) = oneshot::channel();
        let (finish, finish_rx) = oneshot::channel::<()>();
        let server = AbortOnDropHandle::new(tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let body =
                super::super::generation_retry_tests::read_provider_request(&mut socket).await;
            sent.send(serde_json::from_slice::<serde_json::Value>(&body).unwrap())
                .unwrap();
            finish_rx.await.unwrap();
            let body = concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"deferred audit fixture reply\"}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            );
            let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            socket.write_all(response.as_bytes()).await.unwrap();
        }));
        let response = super::super::handlers::handle_v1_chat_command(
            State(app.clone()),
            Path(chat.into()),
            serde_json::to_vec(&serde_json::json!({
                "type": "user_message", "client_request_id": "send-with-held-audit",
                "content": "deferred audit fixture question",
            }))
            .unwrap()
            .into(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::ACCEPTED);
        tokio::time::timeout(Duration::from_secs(10), audit_ready)
            .await
            .expect("deferred result must reach its real audit")
            .unwrap();
        let body = match tokio::time::timeout(Duration::from_secs(10), wire).await {
            Ok(body) => body.expect("the loopback server must receive a valid request"),
            Err(error) => {
                let live = session.lock().await;
                let errors: Vec<_> = live
                    .messages
                    .iter()
                    .filter(|m| m.role == "error")
                    .map(|m| m.content.content_text_only())
                    .collect();
                panic!("Send must reach the provider before the audit is released: {error}; state={:?}, progress={:?}, runtime error={:?}, transcript errors={errors:?}",
                    live.runtime.state, live.turn_progress(), live.runtime.error);
            }
        };
        let messages = body["messages"].to_string();
        assert!(messages.contains("ordinary fixture delivery"));
        assert!(messages.contains("deferred audit fixture question"));
        assert!(!messages.contains("native race result"));

        let done = Arc::new(tokio::sync::Notify::new());
        BRIDGE_SCAN_DONE.with(|hook| *hook.borrow_mut() = Some(done.clone()));
        release_audit.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), done.notified())
            .await
            .expect("bridge must finish its audit while the provider is held");
        assert_eq!(session.lock().await.pending_deliveries.len(), 1);
        assert!(app
            .runtime
            .tool_jobs
            .background_terminal_ref(chat, &receipt.job_id)
            .is_some());

        finish.send(()).unwrap();
        server.await.unwrap();
        app.runtime
            .tool_jobs
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        let mut live = session.lock().await;
        assert!(live.pending_deliveries.is_empty());
        assert_eq!(
            live.messages
                .iter()
                .filter(|m| m.content.content_text_only() == "native race result")
                .count(),
            1
        );
        live.close_event_channel();
        live.queue_notify.notify_waiters();
        drop(live);
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn bridge_revisits_accepted_result_when_its_boundary_opens() {
        let chat = "job-result-boundary-reopens";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        let _reset = HookReset;
        {
            let mut live = session.lock().await;
            live.pending_deliveries.clear();
            live.add_message(receipt_message(&receipt));
            live.queue_processor_running
                .store(true, std::sync::atomic::Ordering::SeqCst);
            assert!(live.start_stream().is_some());
        }
        bridge_scan(&app).await;
        signal_bridge_destination(&app, chat).await;
        {
            let mut live = session.lock().await;
            assert_eq!(live.pending_deliveries.len(), 1);
            assert!(!live.delivery_envelope_boundary_open(&live.pending_deliveries[0]));
            assert_eq!(live.messages.len(), 1);
            live.finish_stream(None);
            assert!(live.delivery_envelope_boundary_open(&live.pending_deliveries[0]));
        }

        signal_bridge_destination(&app, "unrelated-destination").await;
        assert_eq!(session.lock().await.pending_deliveries.len(), 1);
        signal_bridge_destination(&app, chat).await;
        {
            let live = session.lock().await;
            assert!(
                live.pending_deliveries.is_empty(),
                "the previously accepted result must land"
            );
            let landed: Vec<_> = live
                .messages
                .iter()
                .filter(|m| {
                    m.extra.get("tool_job_result").is_some_and(|meta| {
                        meta["job_id"].as_str() == Some(receipt.job_id.as_str())
                    })
                })
                .collect();
            assert_eq!(landed.len(), 1);
            assert_eq!(landed[0].content.content_text_only(), "native race result");
        }
        app.runtime
            .tool_jobs
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        app.runtime.tool_jobs.shutdown().await;
    }

    async fn signal_bridge_destination(app: &AppState, chat: &str) {
        let done = Arc::new(tokio::sync::Notify::new());
        BRIDGE_SCAN_DONE.with(|hook| *hook.borrow_mut() = Some(done.clone()));
        app.runtime
            .tool_jobs
            .delivery_destinations
            .send(chat.into())
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), done.notified())
            .await
            .expect("bridge must process the destination signal");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn bridge_acknowledges_restored_drop_after_owner_replacement() {
        use super::super::types::{ChatSession, DeliveryStatus};

        let chat = "job-drop-owner-replaced";
        let (_temp, app, original, receipt) = policy_fixture(chat).await;
        let revision = app.runtime.tool_jobs.get(chat, &receipt.job_id).unwrap().revision;
        let id = format!("tool_job:{}:{revision}", receipt.job_id);
        let mut replacement = ChatSession::new(chat.into());
        {
            let mut live = original.lock().await;
            live.update_pending_delivery(&id, None, true).unwrap();
            assert_eq!(live.delivery_status(&id), DeliveryStatus::Failed);
            replacement.merge_dropped_deliveries(live.dropped_deliveries_for_snapshot());
        }
        let replacement = Arc::new(tokio::sync::Mutex::new(replacement));
        let sessions = app.chat.sessions.clone();
        let install = replacement.clone();
        let _reset = HookReset;
        BEFORE_BRIDGE_OWNER_CHECK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                sessions.try_write().unwrap().insert(chat.into(), install);
            }));
        });
        bridge_scan(&app).await;
        assert!(app.chat.sessions.is_committed_owner(chat, &replacement));
        assert!(app.runtime.tool_jobs.background_terminal_refs().is_empty());
        let live = replacement.lock().await;
        assert_eq!(live.delivery_status(&id), DeliveryStatus::Failed);
        assert!(live.messages.is_empty());
        assert!(live.pending_deliveries.is_empty());
        assert!(live.delivery_wake_sources.is_empty());
        drop(live);
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn dropped_tool_job_delivery_is_acknowledged_and_eventually_saved() {
        let chat = "dropped-delivery";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        let revision = app
            .runtime
            .tool_jobs
            .get(chat, &receipt.job_id)
            .unwrap()
            .revision;
        let id = format!("tool_job:{}:{revision}", receipt.job_id);
        assert!(!session
            .lock()
            .await
            .update_pending_delivery(&id, None, true)
            .unwrap());
        assert_eq!(
            session.lock().await.delivery_status(&id),
            super::super::types::DeliveryStatus::Failed
        );
        let _reset = HookReset;
        bridge_scan(&app).await;
        {
            let locked = session.lock().await;
            assert!(locked.messages.is_empty());
        }
        app.runtime
            .tool_jobs
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        assert!(app.runtime.tool_jobs.background_terminal_refs().is_empty());
        crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
        assert!(!session.lock().await.trajectory_dirty);
        let done = Arc::new(tokio::sync::Notify::new());
        BRIDGE_SCAN_DONE.with(|hook| *hook.borrow_mut() = Some(done.clone()));
        app.runtime
            .tool_jobs
            .delivery_destinations
            .send(chat.into())
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), done.notified())
            .await
            .unwrap();
        assert!(session.lock().await.messages.is_empty());
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn native_result_inspection_does_not_wait_for_caps_bookkeeping() {
        let chat = "native-inspection-during-caps-write";
        let (_temp, app, _session, receipt) = policy_fixture(chat).await;
        app.gcx.tool_catalog_generations.advance_capabilities();
        let writer = app.gcx.caps_state.write().await;
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            checked_snapshot(&app, chat, &receipt.job_id),
        )
        .await;
        drop(writer);
        let snapshot = result.expect("native inspection waited for caps bookkeeping").unwrap();
        assert_eq!(snapshot.receipt.job_id, receipt.job_id);
        let messages = snapshot.result.unwrap().messages;
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].content.content_text_only(), "native race result");
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn native_result_landing_does_not_wait_for_caps_bookkeeping() {
        let chat = "native-landing-during-caps-write";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        let writer = app.gcx.caps_state.write().await;
        let result = tokio::time::timeout(Duration::from_secs(10), land_deferred_jobs(&app, &session)).await;
        drop(writer);
        result.expect("native landing waited for caps bookkeeping");
        {
            let live = session.lock().await;
            assert!(live.pending_deliveries.is_empty());
            assert_eq!(live.messages.len(), 1);
            assert_eq!(live.messages[0].content.content_text_only(), "native race result");
        }
        app.runtime.tool_jobs.wait_background_ack_for_test(chat, &receipt.job_id).await;
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn released_result_receipt_does_not_require_capabilities() {
        let chat = "released-result-during-caps-write";
        let (_temp, app, _session, receipt) = policy_fixture(chat).await;
        app.runtime.tool_jobs.release_results_over(0);

        let writer = app.gcx.caps_state.write().await;
        let snapshot = tokio::time::timeout(
            Duration::from_secs(5),
            checked_snapshot(&app, chat, &receipt.job_id),
        )
        .await
        .expect("receipt inspection must not wait for the capability writer")
        .expect("receipt inspection must not be refused by the capability writer");
        assert_eq!(snapshot.receipt.job_id, receipt.job_id);
        assert_eq!(snapshot.status, JobStatus::Succeeded);
        assert!(snapshot.result_released);
        assert!(snapshot.result.is_none());
        drop(writer);
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn released_undelivered_result_lands_one_notice_without_wake_and_is_acknowledged() {
        let chat = "released-result";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        app.runtime.tool_jobs.release_results_over(0);
        let released = app.runtime.tool_jobs.get(chat, &receipt.job_id).unwrap();
        assert!(released.result.is_none() && released.result_released);
        assert_eq!(app.runtime.tool_jobs.background_terminal_refs().len(), 1);
        land_deferred_jobs(&app, &session).await;
        {
            let locked = session.lock().await;
            assert_eq!(locked.messages.len(), 1);
            let notice = &locked.messages[0];
            assert_eq!(notice.role, "event");
            let text = notice.content.content_text_only();
            assert!(text.contains("`cat`") && text.contains("`call`"));
            assert!(text.contains("result was not kept") && text.contains("not retried"));
            assert!(!text.contains("native race result"));
            assert_eq!(
                notice.extra["tool_job_result"]["job_id"],
                receipt.job_id.as_str()
            );
            assert!(locked.delivery_wake_sources.is_empty());
            assert!(locked.pending_deliveries.is_empty());
        }
        app.runtime
            .tool_jobs
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        assert!(app.runtime.tool_jobs.background_terminal_refs().is_empty());
        let _reset = HookReset;
        bridge_scan(&app).await;
        land_deferred_jobs(&app, &session).await;
        assert_eq!(session.lock().await.messages.len(), 1);
        app.runtime.tool_jobs.shutdown().await;
    }

    fn not_kept_notices(session: &super::super::types::ChatSession, job_id: &str) -> usize {
        session
            .messages
            .iter()
            .filter(|message| {
                message
                    .extra
                    .get("tool_job_result")
                    .is_some_and(|meta| meta["job_id"] == job_id)
                    && message
                        .content
                        .content_text_only()
                        .contains("result was not kept")
            })
            .count()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn lagged_destination_recovery_does_not_wait_for_unrelated_map_writer() {
        let chat = "stranded-after-destination-lag";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        let _reset = HookReset;
        session.lock().await.add_message(receipt_message(&receipt));
        app.runtime.tool_jobs.evict_record_for_test(&receipt.job_id);
        assert!(!app.runtime.tool_jobs.knows(chat, &receipt.job_id));
        bridge_scan(&app).await;
        assert_eq!(session.lock().await.pending_deliveries.len(), 1);

        let writer = app.chat.sessions.write().await;
        let done = Arc::new(tokio::sync::Notify::new());
        BRIDGE_SCAN_DONE.with(|hook| *hook.borrow_mut() = Some(done.clone()));
        let destinations = &app.runtime.tool_jobs.delivery_destinations;
        let mut witness = destinations.subscribe();
        destinations.send(chat.into()).unwrap();
        for _ in 0..512 {
            destinations.send("unrelated-destination".into()).unwrap();
        }
        assert!(matches!(witness.try_recv(), Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_))));
        let recovered = tokio::time::timeout(Duration::from_secs(10), done.notified()).await;
        drop(writer);
        recovered.expect("lag recovery must not wait for the global session-map writer");

        {
            let live = session.lock().await;
            assert!(live.pending_deliveries.is_empty());
            assert_eq!(not_kept_notices(&live, &receipt.job_id), 1);
            assert!(live.delivery_wake_sources.is_empty());
        }
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn bridge_queue_preserves_chat_order_and_requeues_it_behind_ready_chats() {
        let chat = "serial-destination";
        let (_temp, app, _session, receipt) = policy_fixture(chat).await;
        let terminal = app.runtime.tool_jobs.background_terminal_ref(chat, &receipt.job_id).unwrap();
        let mut queue = BridgeQueue::default();
        queue.push(chat, BridgeWork::Recover);
        assert!(matches!(queue.pop(), Some((id, BridgeWork::Recover)) if id == chat));
        queue.extend([terminal]);
        queue.push(chat, BridgeWork::Recover);
        queue.push(chat, BridgeWork::Recover);
        assert!(queue.pop().is_none());
        queue.push("unrelated-1", BridgeWork::Recover);
        queue.finish(chat.into());
        assert!(matches!(queue.pop(), Some((id, BridgeWork::Recover)) if id == "unrelated-1"));
        assert!(matches!(queue.pop(), Some((id, BridgeWork::Terminal { job_id, .. }))
            if id == chat && job_id == receipt.job_id));
        queue.push("unrelated-2", BridgeWork::Recover);
        queue.finish(chat.into());
        assert!(matches!(queue.pop(), Some((id, BridgeWork::Recover)) if id == "unrelated-2"));
        assert!(matches!(queue.pop(), Some((id, BridgeWork::Recover)) if id == chat));
        queue.finish(chat.into());
        queue.finish("unrelated-1".into());
        queue.finish("unrelated-2".into());
        assert!(queue.pop().is_none());
        assert!(queue.pending.is_empty());
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn bridge_compaction_preserves_live_work_and_active_chat_ownership() {
        let chat = "compacted-destination";
        let (_temp, app, _session, receipt) = policy_fixture(chat).await;
        let terminal = app.runtime.tool_jobs.background_terminal_ref(chat, &receipt.job_id).unwrap();
        let mut queue = BridgeQueue::default();
        queue.push(chat, BridgeWork::Recover);
        assert!(matches!(queue.pop(), Some((id, BridgeWork::Recover)) if id == chat));
        queue.push(chat, BridgeWork::Terminal { job_id: "evicted".into(), revision: 1 });
        queue.push(chat, BridgeWork::Recover);
        queue.extend([terminal.clone(), terminal]);
        queue.push(chat, BridgeWork::Recover);
        for id in 0..BRIDGE_COMPACT_INTERVAL {
            queue.push(&format!("closed-{id}"), BridgeWork::Recover);
        }
        queue.compact(&app);
        assert!(queue.pop().is_none());
        assert_eq!(queue.pending.len(), 1);
        queue.finish(chat.into());
        assert!(matches!(queue.pop(), Some((id, BridgeWork::Recover)) if id == chat));
        queue.finish(chat.into());
        assert!(matches!(queue.pop(), Some((id, BridgeWork::Terminal { job_id, .. }))
            if id == chat && job_id == receipt.job_id));
        queue.finish(chat.into());
        assert!(matches!(queue.pop(), Some((id, BridgeWork::Recover)) if id == chat));
        queue.finish(chat.into());
        assert!(queue.pending.is_empty());
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn destination_recovery_does_not_wait_for_another_chat() {
        recovery_while_other_chat_is_locked(0).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn destination_recovery_does_not_wait_for_another_chats_backlog() {
        recovery_while_other_chat_is_locked(1025).await;
    }

    async fn recovery_while_other_chat_is_locked(retained: usize) {
        let chat = "stranded-behind-another-chat";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        let _reset = HookReset;
        session.lock().await.add_message(receipt_message(&receipt));
        app.runtime.tool_jobs.evict_record_for_test(&receipt.job_id);
        assert_eq!(session.lock().await.pending_deliveries.len(), 1);

        let blocked_id = "blocked-destination";
        let blocked = Arc::new(tokio::sync::Mutex::new(
            super::super::types::ChatSession::new(blocked_id.into()),
        ));
        app.chat.sessions.write().await.insert(blocked_id.into(), blocked.clone());
        for call in 0..retained {
            let job = app.runtime.tool_jobs.submit_background(
                crate::tool_jobs::JobBinding {
                    chat_id: blocked_id.into(),
                    tool_call_id: call.to_string(),
                    ..receipt.binding.clone()
                },
                |_| async {
                    (JobStatus::Succeeded, crate::tool_jobs::JobResult {
                        had_corrections: false,
                        messages: vec![],
                        context_files: vec![],
                    })
                },
            ).await.unwrap();
            app.runtime.tool_jobs.wait_terminal(blocked_id, &job.job_id).await.unwrap();
        }
        assert_eq!(app.runtime.tool_jobs.background_terminal_refs_for_chat(blocked_id).len(), retained);
        if retained == 0 {
            bridge_scan(&app).await;
        }
        let held = blocked.lock().await;
        ensure_bridge(&app);
        let landed = Arc::new(tokio::sync::Notify::new());
        let notify = landed.clone();
        LANDING_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |stage, live| {
                if stage == "appended" && live.chat_id == chat {
                    notify.notify_one();
                }
            }));
        });
        let destinations = &app.runtime.tool_jobs.delivery_destinations;
        destinations.send(blocked_id.into()).unwrap();
        destinations.send(chat.into()).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(10), landed.notified()).await;
        drop(held);
        result.expect("an unrelated session lock blocked destination recovery");
        {
            let live = session.lock().await;
            assert!(live.pending_deliveries.is_empty());
            assert_eq!(not_kept_notices(&live, &receipt.job_id), 1);
            assert!(live.delivery_wake_sources.is_empty());
        }
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_envelope_whose_record_is_gone_is_retired_once() {
        let chat = "stranded-delivery";
        let (temp, app, session, receipt) = policy_fixture(chat).await;
        let revision = app
            .runtime
            .tool_jobs
            .get(chat, &receipt.job_id)
            .unwrap()
            .revision;
        let id = format!("tool_job:{}:{revision}", receipt.job_id);
        let mut other = receipt.clone();
        other.job_id = "tooljob_other_lost".into();
        other.binding.tool_call_id = "other-call".into();
        {
            let mut locked = session.lock().await;
            locked.add_message(receipt_message(&receipt));
            locked.add_message(receipt_message(&other));
        }
        app.runtime.tool_jobs.evict_record_for_test(&receipt.job_id);
        assert!(!app.runtime.tool_jobs.knows(chat, &receipt.job_id));
        let appended = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = appended.clone();
        let reset = HookReset;
        LANDING_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |stage, _| {
                if stage == "appended" {
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            }))
        });
        bridge_scan(&app).await;
        let done = Arc::new(tokio::sync::Notify::new());
        BRIDGE_SCAN_DONE.with(|hook| *hook.borrow_mut() = Some(done.clone()));
        super::super::delivery::drain_deliveries_at_boundary(app.clone(), session.clone()).await;
        tokio::time::timeout(Duration::from_secs(10), done.notified())
            .await
            .expect("the bridge must process the production boundary");
        {
            let locked = session.lock().await;
            assert!(
                locked.pending_deliveries.is_empty(),
                "a stranded envelope must be retired, not retried"
            );
            assert_eq!(not_kept_notices(&locked, &receipt.job_id), 1);
            let notice = locked.messages.last().unwrap();
            assert_eq!(notice.role, "event");
            let text = notice.content.content_text_only();
            assert!(
                text.contains("`cat`") && text.contains("`call`") && text.contains("not retried")
            );
            assert!(locked.delivery_wake_sources.is_empty());
            assert_eq!(
                locked.delivery_status(&id),
                super::super::types::DeliveryStatus::Delivered
            );
        }
        crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
        let stored = super::super::trajectories::load_trajectory_for_chat(app.gcx.clone(), chat)
            .await
            .unwrap();
        assert!(stored.pending_deliveries.is_empty());
        assert_eq!(
            stored
                .messages
                .iter()
                .filter(|message| message
                    .extra
                    .get("tool_job_result")
                    .is_some_and(|meta| meta["job_id"] == receipt.job_id.as_str()))
                .count(),
            1
        );
        signal_bridge_destination(&app, chat).await;
        {
            let locked = session.lock().await;
            assert!(locked.pending_deliveries.is_empty());
            assert_eq!(not_kept_notices(&locked, &receipt.job_id), 1);
        }
        assert_eq!(appended.load(std::sync::atomic::Ordering::SeqCst), 1);
        drop(reset);
        app.runtime.tool_jobs.shutdown().await;

        // A fresh engine restoring the stored chat runs the orphan scan.
        session.lock().await.closed = true;
        drop(session);
        drop(app);
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            temp.path().join("cache"),
            temp.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![temp.path().join("workspace")];
        let fresh = AppState::from_gcx(gcx).await;
        let restored = super::super::session_runtime::get_or_create_session_with_trajectory(
            fresh.clone(),
            &fresh.chat.sessions,
            chat,
        )
        .await
        .unwrap();
        let locked = restored.lock().await;
        let orphan_ids = locked
            .messages
            .iter()
            .filter(|message| {
                message
                    .extra
                    .get("event")
                    .is_some_and(|event| event["source"] == ORPHAN_NOTICE_SOURCE)
            })
            .map(|message| message.extra["event"]["payload"]["job_ids"].clone())
            .collect::<Vec<_>>();
        assert_eq!(orphan_ids, vec![serde_json::json!(["tooljob_other_lost"])]);
        assert_eq!(not_kept_notices(&locked, &receipt.job_id), 1);
        drop(locked);
        fresh.runtime.tool_jobs.shutdown().await;
    }

    fn orphan_reports(session: &super::super::types::ChatSession) -> Vec<serde_json::Value> {
        session
            .messages
            .iter()
            .filter(|message| {
                message
                    .extra
                    .get("event")
                    .is_some_and(|event| event["source"] == ORPHAN_NOTICE_SOURCE)
            })
            .map(|message| message.extra["event"]["payload"]["job_ids"].clone())
            .collect()
    }

    async fn restore(
        app: &AppState,
        chat: &str,
    ) -> Arc<tokio::sync::Mutex<super::super::types::ChatSession>> {
        super::super::session_runtime::get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions,
            chat,
        )
        .await
        .unwrap()
    }

    async fn forget(app: &AppState, chat: &str) {
        let session = app.chat.sessions.write().await.remove(chat).unwrap();
        session.lock().await.closed = true;
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn restore_reports_unknown_deferred_job_once_and_retires_its_envelope() {
        let chat = "restored-stale-envelope";
        let (temp, app, session, receipt) = policy_fixture(chat).await;
        session.lock().await.add_message(receipt_message(&receipt));
        crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
        assert_eq!(session.lock().await.pending_deliveries.len(), 1);
        drop(session);
        forget(&app, chat).await;
        drop(app);

        let fresh = app_in(&temp).await;
        assert!(!fresh.runtime.tool_jobs.knows(chat, &receipt.job_id));
        let restored = restore(&fresh, chat).await;
        {
            let locked = restored.lock().await;
            assert_eq!(
                orphan_reports(&locked),
                vec![serde_json::json!([receipt.job_id])]
            );
            assert!(
                locked.pending_deliveries.is_empty(),
                "the reported call's envelope is retired at restore"
            );
            assert_eq!(not_kept_notices(&locked, &receipt.job_id), 0);
        }
        crate::chat::trajectories::wait_live_writer_for_test(&fresh, &restored).await;
        let stored = super::super::trajectories::load_trajectory_for_chat(fresh.gcx.clone(), chat)
            .await
            .unwrap();
        assert!(stored.pending_deliveries.is_empty());
        assert_eq!(
            stored
                .messages
                .iter()
                .filter(|message| message
                    .extra
                    .get("event")
                    .is_some_and(|event| event["source"] == ORPHAN_NOTICE_SOURCE))
                .count(),
            1
        );
        let count = restored.lock().await.messages.len();
        land_deferred_jobs(&fresh, &restored).await;
        assert_eq!(restored.lock().await.messages.len(), count);
        drop(restored);
        forget(&fresh, chat).await;
        drop(fresh);

        let again = app_in(&temp).await;
        let reopened = restore(&again, chat).await;
        {
            let locked = reopened.lock().await;
            assert_eq!(locked.messages.len(), count);
            assert!(locked.pending_deliveries.is_empty());
        }
        land_deferred_jobs(&again, &reopened).await;
        assert_eq!(reopened.lock().await.messages.len(), count);
        again.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn restore_keeps_envelope_when_the_orphan_report_does_not_land() {
        let chat = "restored-report-refused";
        let (temp, app, session, receipt) = policy_fixture(chat).await;
        {
            let mut locked = session.lock().await;
            locked.add_message(receipt_message(&receipt));
            // A closed delivery queue refuses the orphan report at restore.
            locked.test_queue_capacity = Some(super::super::types::max_queue_size());
            for index in 0..super::super::types::max_queue_size() {
                let mut filler = super::super::types::PendingDelivery::with_id(
                    format!("filler-{index}"),
                    vec![ChatMessage::new("user".into(), "queued".into())],
                    super::super::types::PushMode::Append,
                    "test",
                    false,
                );
                filler.after_tool_call_id = Some("never-answered".into());
                locked.pending_deliveries.push_back(filler);
            }
        }
        crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
        drop(session);
        forget(&app, chat).await;
        drop(app);

        let fresh = app_in(&temp).await;
        crate::privacy::load_privacy_if_needed(fresh.gcx.clone()).await;
        let loaded = super::super::trajectories::load_trajectory_for_chat(fresh.gcx.clone(), chat)
            .await
            .unwrap();
        let mut fixture = super::super::types::ChatSession::new(chat.into());
        fixture.thread = loaded.thread;
        fixture.messages = loaded.messages;
        fixture.pending_deliveries = loaded.pending_deliveries.into();
        fixture.test_queue_capacity = Some(super::super::types::max_queue_size());
        let restored = Arc::new(tokio::sync::Mutex::new(fixture));
        fresh
            .chat
            .sessions
            .write()
            .await
            .insert(chat.into(), restored.clone());
        report_orphan_receipts(&fresh, &restored).await;
        let envelope = |session: &super::super::types::ChatSession| {
            session
                .pending_deliveries
                .iter()
                .filter(|delivery| delivery.deferred_job.is_some())
                .count()
        };
        {
            let locked = restored.lock().await;
            assert!(orphan_reports(&locked).is_empty(), "the report was refused");
            assert_eq!(envelope(&locked), 1, "without a report the envelope stays");
        }

        restored.lock().await.test_queue_capacity = None;
        land_deferred_jobs(&fresh, &restored).await;
        let locked = restored.lock().await;
        assert_eq!(envelope(&locked), 0);
        assert_eq!(not_kept_notices(&locked, &receipt.job_id), 1);
        drop(locked);
        fresh.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn private_readiness_completion_preserves_parked_continuation_through_bridge() {
        let chat = "private-readiness-bridge";
        let (_temp, app, session, old_receipt) = policy_race_fixture(chat).await;
        let old = app
            .runtime
            .tool_jobs
            .wait_terminal(chat, &old_receipt.job_id)
            .await
            .unwrap();
        app.runtime
            .tool_jobs
            .ack_delivered(chat, &old_receipt.job_id, old.revision)
            .await
            .unwrap();
        let receipt = app
            .runtime
            .tool_jobs
            .submit_readiness_with_token(
                crate::tool_jobs::JobBinding {
                    scope_keys: vec![],
                    chat_id: chat.into(),
                    tool_call_id: "private".into(),
                    tool_name: "review_readiness".into(),
                    model: String::new(),
                    turn_id: "original-nonce".into(),
                },
                |_, _| async {
                    (
                        JobStatus::Succeeded,
                        crate::tool_jobs::JobResult {
                            had_corrections: false,
                            messages: vec![],
                            context_files: vec![],
                        },
                    )
                },
            )
            .await
            .unwrap();
        let terminal = app
            .runtime
            .tool_jobs
            .wait_terminal(chat, &receipt.job_id)
            .await
            .unwrap();
        let version = {
            let mut locked = session.lock().await;
            locked.pending_deliveries.clear();
            locked.review_readiness_pending =
                Some(super::super::types::ReviewReadinessContinuation {
                    turn_nonce: "original-nonce".into(),
                    receipt: receipt.clone(),
                    command: locked.active_command.clone(),
                    goal_wake: None,
                    trajectory_version: locked.trajectory_version,
                    thread_fingerprint: serde_json::to_value(&locked.thread).unwrap(),
                    cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    ready: true,
                });
            locked.trajectory_version
        };
        let done = Arc::new(tokio::sync::Notify::new());
        let _reset = HookReset;
        BRIDGE_SCAN_DONE.with(|hook| *hook.borrow_mut() = Some(done.clone()));
        ensure_bridge(&app);
        tokio::time::timeout(Duration::from_secs(10), done.notified())
            .await
            .unwrap();
        {
            let locked = session.lock().await;
            assert_eq!(locked.trajectory_version, version);
            assert!(locked.pending_deliveries.is_empty());
            assert!(locked.messages.is_empty());
        }
        assert!(
            super::super::generation::take_ready_review_continuation(&session)
                .await
                .is_some()
        );
        assert_eq!(
            session
                .lock()
                .await
                .review_readiness_resume_nonce
                .as_deref(),
            Some("original-nonce")
        );
        assert!(
            super::super::generation::take_ready_review_continuation(&session)
                .await
                .is_none()
        );
        app.runtime
            .tool_jobs
            .ack_readiness(chat, &receipt.job_id, terminal.revision)
            .await
            .unwrap();
        app.runtime.tool_jobs.shutdown().await;
    }

    async fn set_result_provider(app: &AppState, endpoint: &str) {
        app.gcx.providers.write().await.add(Box::new(
            crate::providers::instance::ProviderInstance::from_inner(
                "model",
                Box::new(crate::providers::custom::CustomProvider {
                    enabled: true,
                    chat_endpoint: endpoint.into(),
                    ..Default::default()
                }),
            ),
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn parked_final_audit_leaves_chat_and_map_unlocked_and_rechecks_before_append() {
        for change in ["title", "thread-model", "caps", "provider", "session-map", "cancel-delivery"] {
            let chat = format!("parked-job-audit-{change}");
            let (_temp, app, session, receipt) = policy_race_fixture(&chat).await;
            if change == "provider" {
                set_result_provider(&app, "http://127.0.0.1:1").await;
                let caps = app.gcx.published_chat_caps.load_full().unwrap().caps.clone();
                crate::global_context::tests::install_stamped_caps(&app.gcx, caps, 0).await;
                assert!(checked_snapshot(&app, &chat, &receipt.job_id).await.is_ok());
            }
            let _reset = HookReset;
            let (entered, entered_rx) = tokio::sync::oneshot::channel();
            let (release, release_rx) = std::sync::mpsc::channel();
            BEFORE_FINAL_AUDIT.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    entered.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                }));
            });

            let ((), ()) = tokio::join!(land_deferred_jobs(&app, &session), async {
                tokio::time::timeout(Duration::from_secs(5), entered_rx)
                    .await
                    .expect("final audit must be reached")
                    .unwrap();
                assert!(session.try_lock().is_ok());
                let mut sessions = app.chat.sessions.try_write().expect("chat map unlocked");
                match change {
                    "title" => session
                        .try_lock()
                        .unwrap()
                        .set_title("Renamed chat".into(), true),
                    "thread-model" => session.try_lock().unwrap().thread.model = "other".into(),
                    "caps" => {
                        let mut updated = (*app.gcx.published_chat_caps.load_full().unwrap().caps).clone();
                        updated.chat_models.remove("model").unwrap();
                        crate::global_context::tests::install_stamped_caps(&app.gcx, Arc::new(updated), 0).await;
                    }
                    "provider" => {
                        let published = app.gcx.published_chat_caps.load_full().unwrap();
                        set_result_provider(&app, "http://127.0.0.1:2").await;
                        assert!(Arc::ptr_eq(&app.gcx.published_chat_caps.load_full().unwrap(), &published));
                    }
                    "session-map" => {
                        let replacement = super::super::types::ChatSession::new(chat.clone());
                        sessions
                            .insert(chat.clone(), Arc::new(tokio::sync::Mutex::new(replacement)));
                    }
                    "cancel-delivery" => {
                        let mut locked = session.try_lock().unwrap();
                        let id = locked.pending_deliveries[0].id.clone();
                        locked.update_pending_delivery(&id, None, true).unwrap();
                    }
                    _ => unreachable!(),
                }
                release.send(()).unwrap();
            });

            let locked = session.lock().await;
            if change == "title" {
                assert_eq!(locked.thread.title, "Renamed chat");
                assert!(locked.thread.is_title_generated);
                assert_eq!(locked.messages.len(), 1, "renaming must not withhold the result");
                assert_eq!(
                    locked.messages[0].content.content_text_only(),
                    "native race result",
                );
                assert!(locked.pending_deliveries.is_empty());
                drop(locked);
                land_deferred_jobs(&app, &session).await;
                assert_eq!(session.lock().await.messages.len(), 1);
                app.runtime.tool_jobs.shutdown().await;
                continue;
            }
            assert!(
                locked.messages.is_empty(),
                "stale result landed after {change}"
            );
            assert_eq!(
                locked.pending_deliveries.len(),
                usize::from(change != "cancel-delivery")
            );
            assert!(locked
                .pending_deliveries
                .iter()
                .all(|d| d.messages.is_empty()));
            drop(locked);
            assert!(app
                .runtime
                .tool_jobs
                .get(&chat, &receipt.job_id)
                .unwrap()
                .result
                .is_some());
            if matches!(change, "caps" | "provider") {
                assert!(checked_snapshot(&app, &chat, &receipt.job_id).await.is_err());
                land_deferred_jobs(&app, &session).await;
                assert!(session.lock().await.messages.is_empty());
            }
            app.runtime.tool_jobs.shutdown().await;
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn held_file_backed_clearance_allows_in_memory_action_and_rejects_stale_ownership() {
        for change in [
            "unrelated",
            "policy",
            "attachment",
            "receipt",
            "privacy-epoch",
            "evicted",
            "released",
        ] {
            let chat = format!("file-backed-job-audit-{change}");
            let (_temp, app, session, receipt) = policy_fixture_with_path(&chat, true).await;
            session.lock().await.add_message(receipt_message(&receipt));
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let _reset = HookReset;
            BEFORE_FINAL_AUDIT.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    entered_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                }));
            });
            let ((), ()) = tokio::join!(land_deferred_jobs(&app, &session), async {
                tokio::time::timeout(Duration::from_secs(10), entered_rx)
                    .await
                    .expect("must reach the real final path audit")
                    .unwrap();
                let _sessions = app.chat.sessions.try_write().expect("chat map unlocked");
                let mut locked = session
                    .try_lock()
                    .expect("chat unlocked during real clearance");
                assert_eq!(locked.messages.len(), 1);
                assert!(locked.pending_deliveries[0].messages.is_empty());
                let inserted = locked.try_add_event_at_boundary(ChatMessage::new(
                    "event".into(),
                    "unrelated in-memory action".into(),
                ));
                assert!(inserted.is_some());
                match change {
                    "unrelated" => (),
                    "policy" => {
                        app.gcx.privacy_policy_load.try_write().unwrap().policy =
                            Arc::new(refact_privacy::PrivacyPolicy::default());
                    }
                    "attachment" => locked.work_project_root = None,
                    "receipt" => {
                        assert!(locked.messages[0].extra.remove("tool_job").is_some());
                    }
                    "privacy-epoch" => crate::privacy::classification_cache::invalidate(&app.gcx),
                    "evicted" => app.runtime.tool_jobs.evict_record_for_test(&receipt.job_id),
                    "released" => app.runtime.tool_jobs.release_results_over(0),
                    _ => unreachable!(),
                }
                release_tx.send(()).unwrap();
            });
            let locked = session.lock().await;
            assert_eq!(
                locked.messages[1].content.content_text_only(),
                "unrelated in-memory action"
            );
            if change == "unrelated" {
                assert_eq!(locked.messages.len(), 4);
                assert_eq!(
                    locked.messages[2].content.content_text_only(),
                    "native race result"
                );
                assert!(
                    matches!(&locked.messages[3].content, ChatContent::ContextFiles(files) if files.len() == 1)
                );
                assert!(locked.pending_deliveries.is_empty());
            } else {
                assert_eq!(
                    locked.messages.len(),
                    2,
                    "stale clearance landed after {change}"
                );
                assert_eq!(locked.pending_deliveries.len(), 1);
                assert!(locked.pending_deliveries[0].messages.is_empty());
                if !matches!(change, "evicted" | "released") {
                    assert!(app
                        .runtime
                        .tool_jobs
                        .get(&chat, &receipt.job_id)
                        .unwrap()
                        .result
                        .is_some());
                }
            }
            drop(locked);
            if change == "unrelated" {
                app.runtime
                    .tool_jobs
                    .wait_background_ack_for_test(&chat, &receipt.job_id)
                    .await;
                assert!(app.runtime.tool_jobs.background_terminal_refs().is_empty());
            }
            app.runtime.tool_jobs.shutdown().await;
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn final_policy_guard_blocks_reload_through_real_append() {
        let (_temp, app, session, _) = policy_race_fixture("policy-held-append").await;
        let policy = app.gcx.privacy_policy_load.clone();
        let start = Arc::new(std::sync::Barrier::new(2));
        let writer_start = start.clone();
        let append_policy = policy.clone();
        let (probe_tx, probe_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            writer_start.wait();
            let blocked = matches!(policy.try_write(), Err(std::sync::TryLockError::WouldBlock));
            probe_tx.send(blocked).unwrap();
            policy.write().unwrap().policy = Arc::new(refact_privacy::PrivacyPolicy::default());
            done_tx.send(()).unwrap();
        });
        let appended = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_append = appended.clone();
        let _reset = HookReset;
        LANDING_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |stage, session| {
                if stage == "compared" {
                    start.wait();
                    assert!(
                        probe_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
                        "reload writer must be excluded after final comparison"
                    );
                } else if stage == "appended" {
                    assert!(
                        matches!(
                            append_policy.try_write(),
                            Err(std::sync::TryLockError::WouldBlock)
                        ),
                        "the policy read guard must still be held at append"
                    );
                    assert_eq!(session.messages.len(), 1);
                    assert_eq!(
                        session.messages[0].content.content_text_only(),
                        "native race result"
                    );
                    assert!(session.pending_deliveries.is_empty());
                    assert!(
                        matches!(
                            done_rx.try_recv(),
                            Err(std::sync::mpsc::TryRecvError::Empty)
                        ),
                        "policy replacement cannot finish before the actual append"
                    );
                    saw_append.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }))
        });
        land_deferred_jobs(&app, &session).await;
        assert!(
            appended.load(std::sync::atomic::Ordering::SeqCst),
            "real append hook was not reached"
        );
        writer.join().unwrap();
        // Replacement after a valid append does not retroactively erase it.
        assert_eq!(session.lock().await.messages.len(), 1);
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn customization_fence_blocks_writer_and_rejects_prior_revocation() {
        let (_temp, app, session, _) = policy_race_fixture("customization-held-append").await;
        let cache = app.gcx.project_registry_cache.clone();
        let generations = app.gcx.tool_catalog_generations.clone();
        let start = Arc::new(std::sync::Barrier::new(2));
        let writer_start = start.clone();
        let (probe_tx, probe_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            writer_start.wait();
            probe_tx
                .send(matches!(
                    cache.try_write(),
                    Err(std::sync::TryLockError::WouldBlock)
                ))
                .unwrap();
            let mut cache = cache.write().unwrap();
            cache.cache.clear();
            generations.advance_customization();
            done_tx.send(()).unwrap();
        });
        let appended = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_append = appended.clone();
        let append_cache = app.gcx.project_registry_cache.clone();
        let reset = HookReset;
        LANDING_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |stage, session| {
                if stage == "compared" {
                    start.wait();
                    assert!(probe_rx.recv_timeout(Duration::from_secs(5)).unwrap());
                } else if stage == "appended" {
                    assert!(matches!(
                        append_cache.try_write(),
                        Err(std::sync::TryLockError::WouldBlock)
                    ));
                    assert!(matches!(
                        done_rx.try_recv(),
                        Err(std::sync::mpsc::TryRecvError::Empty)
                    ));
                    assert_eq!(session.messages.len(), 1);
                    assert!(session.pending_deliveries.is_empty());
                    saw_append.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }));
        });
        land_deferred_jobs(&app, &session).await;
        assert!(appended.load(std::sync::atomic::Ordering::SeqCst));
        writer.join().unwrap();
        drop(reset);
        land_deferred_jobs(&app, &session).await;
        assert_eq!(session.lock().await.messages.len(), 1);
        app.runtime.tool_jobs.shutdown().await;

        let (_temp, app, session, receipt) =
            policy_race_fixture("customization-before-guard").await;
        let saved = app.gcx.project_registry_cache.read().unwrap().cache.clone();
        let gcx = app.gcx.clone();
        let reached = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_guard = reached.clone();
        let reset = HookReset;
        LANDING_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |stage, _| {
                assert_eq!(stage, "before_guard");
                let mut cache = gcx.project_registry_cache.write().unwrap();
                for cached in cache.cache.values_mut() {
                    cached
                        .registry
                        .modes
                        .get_mut("agent")
                        .unwrap()
                        .tools
                        .retain(|name| name != "cat");
                }
                gcx.tool_catalog_generations.advance_customization();
                saw_guard.store(true, std::sync::atomic::Ordering::SeqCst);
            }));
        });
        land_deferred_jobs(&app, &session).await;
        assert!(reached.load(std::sync::atomic::Ordering::SeqCst));
        drop(reset);
        {
            let session = session.lock().await;
            assert!(session.messages.is_empty());
            assert_eq!(session.pending_deliveries.len(), 1);
            assert!(session.pending_deliveries[0].messages.is_empty());
            assert!(session.pending_deliveries[0].deferred_job.is_some());
        }
        land_deferred_jobs(&app, &session).await;
        assert!(session.lock().await.messages.is_empty());
        let retained = app
            .runtime
            .tool_jobs
            .get_result("customization-before-guard", &receipt.job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            retained.result.unwrap().messages[0]
                .content
                .content_text_only(),
            "native race result"
        );
        {
            let mut cache = app.gcx.project_registry_cache.write().unwrap();
            cache.cache = saved;
            app.gcx.tool_catalog_generations.advance_customization();
        }
        land_deferred_jobs(&app, &session).await;
        land_deferred_jobs(&app, &session).await;
        assert_eq!(session.lock().await.messages.len(), 1);
        app.runtime.tool_jobs.shutdown().await;
    }

    async fn register_child(app: &AppState, chat: &str) -> String {
        use crate::agents::types::{BgAgentKind, CreateAgentRequest};
        let (record, _, _) = app
            .agents
            .create(CreateAgentRequest {
                parent_chat_id: "parent".into(),
                parent_root_chat_id: Some("parent".into()),
                parent_tool_call_id: None,
                kind: BgAgentKind::Subagent,
                config_name: "test".into(),
                title: "child".into(),
                prompt: "test".into(),
                target_files: vec![],
                model: "model".into(),
                model_type: None,
                goal_summary: None,
                plan_present: false,
                worktree_id: None,
                worktree_branch: None,
            })
            .await
            .unwrap();
        app.agents
            .mark_running(&record.agent_id, chat.into())
            .await
            .unwrap();
        let mut config = crate::subchat::test_support::minimal_config(chat, "parent");
        config.model = "model".into();
        config.tools = crate::subchat::ToolsPolicy::Only(vec!["cat".into()]);
        app.agent_executions
            .remember_config(&record.agent_id, config);
        record.agent_id
    }

    #[tokio::test(flavor = "current_thread")]
    async fn child_config_writer_is_blocked_through_actual_append_and_lands_once() {
        let chat = "child-config-fenced";
        let (_temp, app, session, _) = policy_race_fixture(chat).await;
        let id = register_child(&app, chat).await;
        let registry = app.agent_executions.clone();
        let start = Arc::new(std::sync::Barrier::new(2));
        let writer_start = start.clone();
        let (probe_tx, probe_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            writer_start.wait();
            probe_tx
                .send(registry.config_writer_blocked_for_test())
                .unwrap();
            registry.forget_config(&id);
            done_tx.send(()).unwrap();
        });
        let seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let appended = seen.clone();
        let append_registry = app.agent_executions.clone();
        let _reset = HookReset;
        LANDING_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |stage, session| {
                if stage == "compared" {
                    start.wait();
                    assert!(probe_rx.recv_timeout(Duration::from_secs(5)).unwrap());
                } else if stage == "appended" {
                    assert!(append_registry.config_writer_blocked_for_test());
                    assert_eq!(session.messages.len(), 1);
                    assert!(matches!(
                        done_rx.try_recv(),
                        Err(std::sync::mpsc::TryRecvError::Empty)
                    ));
                    appended.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }))
        });
        land_deferred_jobs(&app, &session).await;
        assert!(seen.load(std::sync::atomic::Ordering::SeqCst));
        writer.join().unwrap();
        land_deferred_jobs(&app, &session).await;
        assert_eq!(session.lock().await.messages.len(), 1);
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn child_config_revoked_missing_or_legacy_at_final_guard_retains_result() {
        for state in ["revoked", "missing", "legacy"] {
            let chat = format!("child-config-{state}");
            let (_temp, app, session, receipt) = policy_race_fixture(&chat).await;
            let id = register_child(&app, &chat).await;
            let registry = app.agent_executions.clone();
            let reached = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let saw_guard = reached.clone();
            let _reset = HookReset;
            LANDING_HOOK.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move |stage, _| {
                    assert_eq!(stage, "before_guard");
                    if state == "missing" {
                        registry.forget_config(&id);
                    } else {
                        let mut config = registry.saved_config(&id).unwrap();
                        config.tools = if state == "legacy" {
                            crate::subchat::ToolsPolicy::All
                        } else {
                            crate::subchat::ToolsPolicy::None
                        };
                        registry.remember_config(&id, config);
                    }
                    saw_guard.store(true, std::sync::atomic::Ordering::SeqCst);
                }))
            });
            land_deferred_jobs(&app, &session).await;
            assert!(reached.load(std::sync::atomic::Ordering::SeqCst));
            let locked = session.lock().await;
            assert!(locked.messages.is_empty());
            assert_eq!(locked.pending_deliveries.len(), 1);
            assert!(locked.pending_deliveries[0].messages.is_empty());
            assert!(locked.pending_deliveries[0].deferred_job.is_some());
            drop(locked);
            let retained = app
                .runtime
                .tool_jobs
                .get_result(&chat, &receipt.job_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                retained.result.unwrap().messages[0]
                    .content
                    .content_text_only(),
                "native race result"
            );
            app.runtime.tool_jobs.shutdown().await;
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn policy_replaced_before_final_guard_retains_source_free_reference() {
        let (_temp, app, session, receipt) = policy_race_fixture("policy-before-guard").await;
        let policy = app.gcx.privacy_policy_load.clone();
        let reached = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_guard = reached.clone();
        let _reset = HookReset;
        LANDING_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |stage, _| {
                if stage == "before_guard" {
                    let policy = policy.clone();
                    std::thread::spawn(move || {
                        policy.write().unwrap().policy =
                            Arc::new(refact_privacy::PrivacyPolicy::default());
                    })
                    .join()
                    .unwrap();
                    saw_guard.store(true, std::sync::atomic::Ordering::SeqCst);
                } else {
                    panic!("changed policy must fail the final pointer comparison before {stage}");
                }
            }))
        });
        land_deferred_jobs(&app, &session).await;
        assert!(reached.load(std::sync::atomic::Ordering::SeqCst));
        {
            let session = session.lock().await;
            assert!(session.messages.is_empty());
            assert_eq!(session.pending_deliveries.len(), 1);
            assert!(session.pending_deliveries[0].messages.is_empty());
            assert!(session.pending_deliveries[0].deferred_job.is_some());
        }
        let retained = app
            .runtime
            .tool_jobs
            .get_result("policy-before-guard", &receipt.job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            retained.result.unwrap().messages[0]
                .content
                .content_text_only(),
            "native race result"
        );
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test]
    async fn authority_revoked_after_enqueue_retains_reference_and_native_payload() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        crate::yaml_configs::project_configs_bootstrap::global_configs_try_create_all(
            &gcx.config_dir,
        )
        .await
        .unwrap();
        let workspace = tempfile::tempdir().unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![workspace.path().into()];
        let app = AppState::from_gcx(gcx).await;
        let chat_id = "deferred-revoked";
        let session = Arc::new(tokio::sync::Mutex::new(
            super::super::types::ChatSession::new(chat_id.into()),
        ));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.into(), session.clone());
        let receipt = app
            .runtime
            .tool_jobs
            .submit_background(
                crate::tool_jobs::JobBinding {
                    scope_keys: vec![],
                    chat_id: chat_id.into(),
                    tool_call_id: "call".into(),
                    tool_name: "cat".into(),
                    model: "model".into(),
                    turn_id: "turn".into(),
                },
                |_| async {
                    (
                        JobStatus::Succeeded,
                        crate::tool_jobs::JobResult {
                            had_corrections: false,
                            messages: vec![ChatMessage::new(
                                "tool".into(),
                                "retained exact native result".into(),
                            )],
                            context_files: vec![],
                        },
                    )
                },
            )
            .await
            .unwrap();
        let snapshot = app
            .runtime
            .tool_jobs
            .wait_terminal(chat_id, &receipt.job_id)
            .await
            .unwrap();
        let mut pending = super::super::types::PendingDelivery::with_id(
            format!("tool_job:{}:{}", receipt.job_id, snapshot.revision),
            vec![],
            super::super::types::PushMode::Append,
            "tool_job.completed",
            false,
        );
        pending.deferred_job = Some(refact_core::chat_types::DeferredJobRef {
            job_id: receipt.job_id.clone(),
            revision: snapshot.revision,
            chat_id: chat_id.into(),
            tool_call_id: "call".into(),
            tool_name: "cat".into(),
            model: "model".into(),
            turn_id: "turn".into(),
        });
        session.lock().await.enqueue_delivery(pending).unwrap();
        // The queue boundary is a deterministic barrier: revoke after acceptance,
        // before the async coordinator can resolve any native payload.
        session.lock().await.thread.mode = "NO_TOOLS".into();
        land_deferred_jobs(&app, &session).await;
        {
            let session = session.lock().await;
            assert!(session.messages.is_empty());
            assert_eq!(session.pending_deliveries.len(), 1);
        }
        session.lock().await.closed = true;
        land_deferred_jobs(&app, &session).await;
        assert!(session.lock().await.messages.is_empty());
        app.chat.sessions.write().await.remove(chat_id);
        land_deferred_jobs(&app, &session).await;
        assert!(!app.chat.sessions.read().await.contains_key(chat_id));
        let retained = app
            .runtime
            .tool_jobs
            .get_result(chat_id, &receipt.job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            retained.result.unwrap().messages[0]
                .content
                .content_text_only(),
            "retained exact native result"
        );
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test]
    async fn retained_terminal_scan_survives_lag_and_receipt_is_not_success() {
        let runtime = crate::tool_jobs::JobRuntime::new(2, 65536);
        let mut events = runtime.subscribe();
        let mut ids = Vec::new();
        for index in 0..2 {
            let receipt = runtime
                .submit_background(
                    crate::tool_jobs::JobBinding {
                        scope_keys: vec![],
                        chat_id: "owner".into(),
                        tool_call_id: format!("call-{index}"),
                        tool_name: "cat".into(),
                        model: "model".into(),
                        turn_id: "turn".into(),
                    },
                    |_| async {
                        (
                            JobStatus::Failed,
                            crate::tool_jobs::JobResult {
                                had_corrections: false,
                                messages: vec![ChatMessage::new(
                                    "tool".into(),
                                    "plain result, not JSON".into(),
                                )],
                                context_files: vec![],
                            },
                        )
                    },
                )
                .await
                .unwrap();
            let message = receipt_message(&receipt);
            assert_eq!(message.tool_failed, None);
            assert_eq!(message.extra["tool_job"]["status"], "accepted");
            ids.push(receipt.job_id);
        }
        for id in &ids {
            runtime.wait_terminal("owner", id).await.unwrap();
        }
        // Discard hints entirely: state reconciliation still finds both records.
        while events.try_recv().is_ok() {}
        let retained = runtime.background_terminals();
        assert_eq!(retained.len(), 2);
        assert!(retained
            .iter()
            .all(|snapshot| snapshot.status == JobStatus::Failed));
        assert!(retained
            .iter()
            .all(|snapshot| snapshot.result.as_ref().unwrap().messages[0]
                .content
                .content_text_only()
                == "plain result, not JSON"));
        runtime.shutdown().await;
    }
}

fn dropped_delivery(session: &super::types::ChatSession, delivery_id: &str) -> bool {
    matches!(
        session.delivery_status(delivery_id),
        super::types::DeliveryStatus::Failed
            | super::types::DeliveryStatus::Expired
            | super::types::DeliveryStatus::Superseded
            | super::types::DeliveryStatus::Sealed
    )
}

fn open_session(
    app: &AppState,
    chat_id: &str,
) -> Option<Arc<tokio::sync::Mutex<super::types::ChatSession>>> {
    app.chat.sessions.committed_session(chat_id)
}

pub(crate) fn metadata(
    receipt: &JobReceipt,
    status: JobStatus,
    revision: u64,
    available: bool,
) -> serde_json::Value {
    let mut value = serde_json::to_value(receipt).expect("receipt serializes");
    value["status"] = serde_json::to_value(status).expect("status serializes");
    value["revision"] = revision.into();
    value["result_available"] = available.into();
    value
}

/// Rechecks BOTH present tool authority and present destination privacy. The retained
/// native result is not modified when a destination cannot currently receive it.
pub(crate) async fn checked_snapshot(
    app: &AppState,
    chat_id: &str,
    job_id: &str,
) -> Result<JobSnapshot, String> {
    let snapshot = app
        .runtime
        .tool_jobs
        .get_result(chat_id, job_id)
        .await?
        .ok_or("tool job not found")?;
    let session_arc = open_session(app, chat_id).ok_or("chat unavailable")?;
    let (thread, owner) = {
        let session = session_arc.lock().await;
        if session.closed || session.chat_id != chat_id {
            return Err("chat unavailable".into());
        }
        (session.thread.clone(), DeliveryOwner::capture(&session)?)
    };
    let stamp = capture_current_clearance(app).await?;
    let destination = if snapshot.result.is_some() {
        Some(ResultDestination::resolve(app, &thread.model, &stamp).await?)
    } else {
        None
    };
    let customization =
        crate::yaml_configs::customization_registry::customization_generation(&app.gcx);
    let agent_id = app.agents.find_agent_id_by_child_chat_id(chat_id).await;
    let authority = current_tool_authority(
        app,
        &thread,
        &thread.model,
        agent_id.as_deref(),
        &snapshot.receipt.binding.tool_name,
    );
    if destination.is_some() {
        super::handlers::instant_settings::with_cache_only_caps(authority).await?;
    } else {
        authority.await?;
    }
    let gcx = app.gcx.clone();
    let audit_model = destination.as_ref().map(|destination| destination.model.clone());
    let (checked, stamp) = tokio::task::spawn_blocking(move || {
        check_execution_scope(&thread, &snapshot.receipt.binding, &stamp)?;
        if let Some(result) = snapshot.result.as_ref() {
            let model = audit_model.ok_or("result destination unresolved")?;
            audit_native_result(&gcx, result, &model).map_err(|error| error.to_string())?;
        }
        stamp.finish_audit(&gcx)?;
        Ok::<_, String>((snapshot, stamp))
    })
    .await
    .map_err(|_| "job clearance unavailable")??;
    if app.agents.find_agent_id_by_child_chat_id(chat_id).await != agent_id {
        return Err("job destination changed".into());
    }
    let (_owner_guard, session) = lock_current_session(app, chat_id, &session_arc)
        .await
        .ok_or("chat unavailable")?;
    let validate = |config: Option<&crate::subchat::SubchatConfig>| {
        if agent_id.is_some() && !config_allows(config, &checked.receipt.binding.tool_name) {
            return Err("job authority changed".into());
        }
        let _customization = app
            .gcx
            .project_registry_cache
            .try_read()
            .map_err(|_| "job authority changed")?;
        if app
            .gcx
            .tool_catalog_generations
            .customization
            .load(std::sync::atomic::Ordering::Acquire)
            != customization
        {
            return Err("job authority changed".into());
        }
        let _destination = destination
            .as_ref()
            .map(|destination| destination.try_pin(app).ok_or("result destination changed"))
            .transpose()?;
        if session.closed
            || !owner.matches(&session)
            || !owner.allows(&checked.receipt.binding.tool_name)
        {
            return Err("job destination changed".into());
        }
        let _privacy = stamp
            .try_commit_scope(&app.gcx)
            .ok_or("job clearance changed")?;
        Ok(checked)
    };
    match agent_id.as_deref() {
        Some(id) => app.agent_executions.with_config_read_scope(id, validate),
        None => validate(None),
    }
}

struct ResultDestination {
    caps: Arc<crate::caps::CodeAssistantCaps>,
    model: crate::caps::BaseModelRecord,
    provider_revision: Option<u64>,
}

impl ResultDestination {
    async fn resolve(app: &AppState, requested: &str, stamp: &ClearanceStamp) -> Result<Self, String> {
        let published = app
            .gcx
            .published_chat_caps
            .load_full()
            .ok_or("result destination unresolved")?;
        let caps = super::handlers::instant_settings::with_cache_only_caps(
            crate::global_context::try_load_caps_quickly_if_not_present(app.gcx.clone(), 0),
        )
        .await
        .map_err(|_| "result destination unresolved")?;
        if !Arc::ptr_eq(&published.caps, &caps)
            || published.raw_project_root.as_ref() != stamp.workspaces().first()
        {
            return Err("result destination changed".into());
        }
        let model = crate::caps::resolve_chat_model(caps.clone(), requested)
            .map_err(|_| "result destination unresolved")?
            .base
            .clone();
        let provider = model.id.split('/').next().unwrap_or_default();
        let destination = Self {
            provider_revision: published.provider_revisions.get(provider).copied(),
            caps,
            model,
        };
        if destination.try_pin(app).is_none() {
            return Err("result destination changed".into());
        }
        Ok(destination)
    }

    fn try_pin<'a>(&self, app: &'a AppState) -> Option<(
        parking_lot::RwLockReadGuard<'a, ()>,
        tokio::sync::watch::Ref<'a, refact_providers::ProviderDispatchSnapshot>,
    )> {
        let caps = app.gcx.try_pin_chat_caps(&self.caps)?;
        let authority = &app.gcx.provider_dispatch_authority;
        let providers = authority.snapshot();
        let provider = self.model.id.split('/').next().unwrap_or_default();
        (!authority.is_closed() && providers.instance(provider).caps_revision == self.provider_revision)
            .then_some((caps, providers))
    }
}

fn check_execution_scope(
    thread: &super::types::ThreadParams,
    binding: &crate::tool_jobs::JobBinding,
    stamp: &ClearanceStamp,
) -> Result<(), String> {
    for key in &binding.scope_keys {
        if let crate::tool_jobs::ScopeKey::Worktree {
            project,
            root,
        } = key
        {
            let scope_matches = match thread.worktree.as_ref() {
                Some(worktree) => {
                    &worktree.source_workspace_root == project && &worktree.root == root
                }
                None => stamp.workspaces().iter().any(|configured| {
                    std::fs::canonicalize(configured)
                        .ok()
                        .is_some_and(|canonical| {
                            let canonical = dunce::simplified(&canonical);
                            canonical == project && canonical == root
                        })
                }),
            };
            if !scope_matches {
                return Err("job execution scope no longer attached".into());
            }
        }
    }
    Ok(())
}

fn audit_native_result(
    gcx: &Arc<crate::global_context::GlobalContext>,
    result: &crate::tool_jobs::JobResult,
    model: &crate::caps::BaseModelRecord,
) -> Result<(), PathCheckError> {
    use std::path::{Path, PathBuf};

    let diff_paths: Vec<_> = result
        .messages
        .iter()
        .filter(|message| message.role == "diff")
        .filter_map(|message| match &message.content {
            ChatContent::SimpleText(text) => {
                serde_json::from_str::<Vec<crate::call_validation::DiffChunk>>(text).ok()
            }
            _ => None,
        })
        .flatten()
        .flat_map(|diff| {
            std::iter::once(PathBuf::from(diff.file_name)).chain(
                diff.file_name_rename
                    .filter(|path| !path.is_empty())
                    .map(PathBuf::from),
            )
        })
        .collect();
    check_paths(
        gcx,
        &crate::privacy::records::provider_destination(&model.id),
        context_file_paths(&result.messages)
            .chain(
                result
                    .context_files
                    .iter()
                    .map(|file| Path::new(&file.file_name)),
            )
            .chain(diff_paths.iter().map(PathBuf::as_path)),
    )
}

async fn capture_current_clearance(app: &AppState) -> Result<ClearanceStamp, String> {
    crate::privacy::load_privacy_if_needed(app.gcx.clone()).await;
    let gcx = app.gcx.clone();
    tokio::task::spawn_blocking(move || ClearanceStamp::capture(&gcx))
        .await
        .map_err(|_| "job clearance unavailable")?
}

/// Present tool authority for the exact captured chat destination.
async fn current_tool_authority(
    app: &AppState,
    thread: &super::types::ThreadParams,
    model_id: &str,
    agent_id: Option<&str>,
    tool_name: &str,
) -> Result<(), String> {
    let catalog = app
        .tool_registry
        .acquire_tool_catalog(
            &thread.mode,
            Some(model_id),
            thread
                .worktree
                .as_ref()
                .map(|w| w.root.to_string_lossy().into_owned())
                .as_deref(),
        )
        .await;
    if !catalog.index.tools.iter().any(|t| t.name == tool_name) {
        return Err("tool result withheld by current tool authority".into());
    }
    if let Some(agent_id) = agent_id {
        let config = app.agent_executions.saved_config(agent_id);
        if !config_allows(config.as_ref(), tool_name) {
            return Err("tool is outside accepted child authority".into());
        }
    }
    Ok(())
}

fn config_allows(config: Option<&crate::subchat::SubchatConfig>, name: &str) -> bool {
    config.is_some_and(|config| {
        !matches!(config.tools, crate::subchat::ToolsPolicy::All)
            && (config.tools.allows_tool(name)
                || (matches!(name, "mcp_call" | "mcp_tool_search")
                    && crate::agents::tool_authority::allows_dispatch(&config.tools, name)))
    })
}

const MAX_BRIDGE_CHATS: usize = 8;
const BRIDGE_COMPACT_INTERVAL: usize = 1024;

#[derive(Clone, PartialEq, Eq, Hash)]
enum BridgeWork {
    Terminal { job_id: String, revision: u64 },
    Recover,
}

#[derive(Default)]
struct BridgeQueue {
    // An entry remains present while its chat is running, even with no queued work.
    pending: std::collections::HashMap<String, PendingBridgeChat>,
    ready: std::collections::VecDeque<String>,
    added_since_compaction: usize,
}

#[derive(Default)]
struct PendingBridgeChat {
    work: std::collections::VecDeque<BridgeWork>,
    queued: std::collections::HashSet<BridgeWork>,
}

impl BridgeQueue {
    fn push(&mut self, chat: &str, work: BridgeWork) {
        let waiting = self.pending.entry(chat.to_owned()).or_insert_with(|| {
            self.ready.push_back(chat.to_owned());
            Default::default()
        });
        let new = match &work {
            BridgeWork::Terminal { .. } => waiting.queued.insert(work.clone()),
            BridgeWork::Recover => !matches!(waiting.work.back(), Some(BridgeWork::Recover)),
        };
        if new {
            waiting.work.push_back(work);
            self.added_since_compaction += 1;
        }
    }

    fn extend(&mut self, terminals: impl IntoIterator<Item = crate::tool_jobs::TerminalRef>) {
        for terminal in terminals {
            self.push(&terminal.receipt.binding.chat_id, BridgeWork::Terminal {
                job_id: terminal.receipt.job_id,
                revision: terminal.revision,
            });
        }
    }

    fn pop(&mut self) -> Option<(String, BridgeWork)> {
        let chat = self.ready.pop_front()?;
        let waiting = self.pending.get_mut(&chat).unwrap();
        let work = waiting.work.pop_front().unwrap();
        waiting.queued.remove(&work);
        Some((chat, work))
    }

    fn finish(&mut self, chat: String) {
        if self.pending[&chat].work.is_empty() {
            self.pending.remove(&chat);
        } else {
            self.ready.push_back(chat);
        }
    }

    fn compact(&mut self, app: &AppState) {
        self.added_since_compaction = 0;
        if self.pending.values().map(|chat| chat.work.len()).sum::<usize>() < BRIDGE_COMPACT_INTERVAL {
            return;
        }
        let chats: std::collections::HashSet<_> = app.chat.sessions.committed_session_candidates().into_iter().collect();
        let terminals: std::collections::HashMap<_, _> = app.runtime.tool_jobs.background_terminal_refs()
            .into_iter().map(|terminal| (terminal.receipt.job_id, terminal.revision)).collect();
        for (chat, waiting) in &mut self.pending {
            let mut previous_recovery = false;
            waiting.work.retain(|work| match work {
                BridgeWork::Terminal { job_id, revision } => {
                    if terminals.get(job_id) == Some(revision) {
                        previous_recovery = false;
                        true
                    } else {
                        waiting.queued.remove(work);
                        false
                    }
                }
                BridgeWork::Recover if chats.contains(chat) && !previous_recovery => {
                    previous_recovery = true;
                    true
                }
                BridgeWork::Recover => false,
            });
        }
        self.ready.retain(|chat| {
            if self.pending[chat].work.is_empty() {
                self.pending.remove(chat);
                false
            } else {
                true
            }
        });
    }
}

pub(crate) fn ensure_bridge(app: &AppState) {
    use futures::StreamExt;

    let mut events = app.runtime.tool_jobs.subscribe();
    let mut destinations = app.runtime.tool_jobs.delivery_destinations.subscribe();
    let app = app.clone();
    app.runtime
        .tool_jobs
        .clone()
        .install_completion_bridge(move |mut stop| {
            tokio::spawn(async move {
                let jobs = &app.runtime.tool_jobs;
                let mut queue = BridgeQueue::default();
                let mut active = futures::stream::FuturesUnordered::new();
                queue.extend(jobs.background_terminal_refs());
                loop {
                    while active.len() < MAX_BRIDGE_CHATS {
                        let Some((chat, work)) = queue.pop() else { break };
                        active.push(run_bridge_work(&app, chat, work));
                    }
                    #[cfg(test)]
                    if active.is_empty() {
                        tests::bridge_scan_done();
                    }
                    // Keep intake open for other chats even when a single destination
                    // has many queued references. Compact stale hints, not live work.
                    if queue.added_since_compaction >= BRIDGE_COMPACT_INTERVAL {
                        queue.compact(&app);
                    }
                    tokio::select! {
                        Some(chat) = active.next(), if !active.is_empty() => queue.finish(chat),
                        event = events.recv() => match event {
                            Ok(event) => queue.extend(jobs.background_terminal_ref(&event.binding.chat_id, &event.job_id)),
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                queue.extend(jobs.background_terminal_refs());
                            },
                            Err(_) => break,
                        },
                        destination = destinations.recv() => match destination {
                            Ok(chat) => {
                                queue.push(&chat, BridgeWork::Recover);
                                queue.extend(jobs.background_terminal_refs_for_chat(&chat));
                            },
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                for chat in app.chat.sessions.committed_session_candidates() {
                                    queue.push(&chat, BridgeWork::Recover);
                                }
                                queue.extend(jobs.background_terminal_refs());
                            },
                            Err(_) => break,
                        },
                        _ = stop.changed() => break,
                        _ = app.gcx.shutdown.cancelled() => break,
                    }
                }
                while active.next().await.is_some() {}
            })
        });
}

async fn run_bridge_work(app: &AppState, chat: String, work: BridgeWork) -> String {
    match work {
        BridgeWork::Terminal { job_id, revision } => {
            if let Some(snapshot) = app.runtime.tool_jobs.background_terminal_ref(&chat, &job_id)
                .filter(|snapshot| snapshot.revision == revision)
            {
                deliver_terminal_reference(app, snapshot).await;
            }
        }
        BridgeWork::Recover => {
            if let Some(session) = open_session(app, &chat) {
                land_stranded_deferred_jobs(app, &session).await;
            }
        }
    }
    chat
}

async fn deliver_terminal_reference(app: &AppState, snapshot: crate::tool_jobs::TerminalRef) {
    let binding = &snapshot.receipt.binding;
    let job_id = &snapshot.receipt.job_id;
    let id = format!("tool_job:{}:{}", job_id, snapshot.revision);
    let Some(session) = open_session(app, &binding.chat_id) else {
        return;
    };
    #[cfg(test)]
    tests::before_bridge_owner_check();
    let dropped = lock_current_session(app, &binding.chat_id, &session)
        .await
        .is_some_and(|(_owner, session)| dropped_delivery(&session, &id));
    if dropped {
        let _ = app.runtime.tool_jobs
            .ack_delivered(&binding.chat_id, job_id, snapshot.revision)
            .await;
        return;
    }
    drop(session);
    let mut delivery = super::types::PendingDelivery::with_id(
        id.clone(),
        vec![],
        super::types::PushMode::Append,
        "tool_job.completed",
        true,
    );
    // Scope keys stay inside the in-memory runtime. This public
    // reference grants no authority and contains no native output.
    delivery.deferred_job = Some(refact_core::chat_types::DeferredJobRef {
        job_id: job_id.clone(),
        revision: snapshot.revision,
        chat_id: binding.chat_id.clone(),
        tool_call_id: binding.tool_call_id.clone(),
        tool_name: binding.tool_name.clone(),
        model: binding.model.clone(),
        turn_id: binding.turn_id.clone(),
    });
    delivery.after_tool_call_id = Some(binding.tool_call_id.clone());
    if let Err(error) = super::delivery::deliver_to_open_chat_with_receipt(
        app.clone(),
        &binding.chat_id,
        delivery,
    )
    .await
    {
        tracing::debug!(%job_id, %error, "tool job reference remains retained");
        return;
    }
    if let Some(session) = open_session(app, &binding.chat_id) {
        land_deferred_jobs(app, &session).await;
        let status = lock_current_session(app, &binding.chat_id, &session)
            .await
            .map(|(_owner, live)| {
                let wake = !live.closed
                    && !live.delivery_wake_sources.is_empty()
                    && matches!(
                        live.runtime.state,
                        super::types::SessionState::Idle
                            | super::types::SessionState::Completed
                            | super::types::SessionState::WaitingUserInput
                    );
                let settled = live.delivered_delivery_ids.contains(&id)
                    || dropped_delivery(&live, &id);
                (wake, live.queue_processor_running.clone(), live.queue_notify.clone(), settled)
            });
        let Some((wake, running, notify, settled)) = status else {
            return;
        };
        if wake && !running.swap(true, std::sync::atomic::Ordering::SeqCst) {
            tokio::spawn(super::queue::process_command_queue(
                app.clone(),
                session.clone(),
                running,
            ));
        } else if wake {
            notify.notify_one();
        }
        if settled {
            let _ = app
                .runtime
                .tool_jobs
                .ack_delivered(&binding.chat_id, job_id, snapshot.revision)
                .await;
        }
    }
}

struct DeliveryOwner {
    chat_id: String,
    thread: serde_json::Value,
    work_project_root: Option<std::path::PathBuf>,
    allowed_tools: Vec<String>,
}

impl DeliveryOwner {
    fn thread_for_delivery(
        thread: &super::types::ThreadParams,
    ) -> serde_json::Result<serde_json::Value> {
        let mut value = serde_json::to_value(thread)?;
        if let Some(fields) = value.as_object_mut() {
            fields.remove("title");
            fields.remove("is_title_generated");
        }
        Ok(value)
    }

    fn capture(session: &super::types::ChatSession) -> Result<Self, String> {
        Ok(Self {
            chat_id: session.chat_id.clone(),
            thread: Self::thread_for_delivery(&session.thread)
                .map_err(|_| "job destination unavailable")?,
            work_project_root: session.work_project_root.clone(),
            allowed_tools: session.active_command.allowed_tools.clone(),
        })
    }

    fn matches(&self, session: &super::types::ChatSession) -> bool {
        session.chat_id == self.chat_id
            && session.work_project_root == self.work_project_root
            && session.active_command.allowed_tools == self.allowed_tools
            && Self::thread_for_delivery(&session.thread).ok().as_ref() == Some(&self.thread)
    }

    fn allows(&self, tool: &str) -> bool {
        self.allowed_tools.is_empty() || self.allowed_tools.iter().any(|name| name == tool)
    }
}

async fn lock_current_session<'a>(
    app: &AppState,
    chat_id: &str,
    session_arc: &'a Arc<tokio::sync::Mutex<super::types::ChatSession>>,
) -> Option<(
    super::session::SessionOwnerGuard,
    tokio::sync::MutexGuard<'a, super::types::ChatSession>,
)> {
    if !app.chat.sessions.is_committed_owner(chat_id, session_arc) {
        return None;
    }
    let session = session_arc.lock().await;
    // Callers hold this permit only for synchronous checks/updates after the
    // session lock. Replacement of this chat still serializes with the effect.
    let owner = app.chat.sessions.owner_guard(chat_id)?;
    owner.is_owner(session_arc).then_some((owner, session))
}

fn receipt_ownership(
    session: &super::types::ChatSession,
    reference: &refact_core::chat_types::DeferredJobRef,
) -> Vec<(String, serde_json::Value)> {
    session
        .messages
        .iter()
        .filter_map(|message| {
            let meta = message.extra.get("tool_job")?;
            (message.role == "tool"
                && message.tool_call_id == reference.tool_call_id
                && meta["job_id"] == reference.job_id
                && meta["status"] == "accepted")
                .then(|| (message.message_id.clone(), meta.clone()))
        })
        .collect()
}

fn format_landing_messages(
    mut result: crate::tool_jobs::JobResult,
    reference: &refact_core::chat_types::DeferredJobRef,
) -> Vec<ChatMessage> {
    if !result.context_files.is_empty() {
        let mut message = ChatMessage::default();
        message.role = "context_file".into();
        message.content = ChatContent::ContextFiles(result.context_files);
        result.messages.push(message);
    }
    for (index, message) in result.messages.iter_mut().enumerate() {
        let original_role = message.role.clone();
        let original_call = message.tool_call_id.clone();
        message.message_id = format!(
            "tool_job:{}:{}:{}",
            reference.job_id, reference.revision, index
        );
        message.extra.insert(
            "tool_job_result".into(),
            serde_json::json!({
                "job_id": reference.job_id, "revision": reference.revision,
                "tool_call_id": original_call, "original_role": original_role,
                "actor": "tool_completion", "tool_name": reference.tool_name,
            }),
        );
        if message.role == "tool" {
            message.role = "event".into();
            message.tool_call_id.clear();
            message.extra.insert(
                "event".into(),
                serde_json::json!({
                    "subkind":"system_notice", "source":"tool_job.completed",
                    "payload":{"actor":"tool_completion", "job_id":reference.job_id}
                }),
            );
        }
    }
    result.messages
}

/// Resolve source-free references only at an open boundary. The session/owner
/// guards fence lifecycle and thread changes; native output is never placed in
/// a pending envelope, even transiently. A concurrent second resolver loses the
/// pending-id comparison and therefore cannot append twice.
pub(crate) async fn land_deferred_jobs(
    app: &AppState,
    session_arc: &Arc<tokio::sync::Mutex<super::types::ChatSession>>,
) {
    land_deferred_jobs_matching(app, session_arc, |_, _| true).await;
}

async fn land_stranded_deferred_jobs(
    app: &AppState,
    session_arc: &Arc<tokio::sync::Mutex<super::types::ChatSession>>,
) {
    land_deferred_jobs_matching(app, session_arc, |chat, job| {
        !app.runtime.tool_jobs.knows(chat, job)
    }).await;
}

async fn land_deferred_jobs_matching(
    app: &AppState,
    session_arc: &Arc<tokio::sync::Mutex<super::types::ChatSession>>,
    include: impl Fn(&str, &str) -> bool,
) {
    let candidates = {
        let session = session_arc.lock().await;
        if session.closed {
            return;
        }
        session
            .pending_deliveries
            .iter()
            .filter(|d| d.deferred_job.is_some() && session.delivery_envelope_boundary_open(d))
            .cloned()
            .collect::<Vec<_>>()
    };
    for pending in candidates {
        let Some(reference) = pending.deferred_job.as_ref() else {
            continue;
        };
        if !include(&reference.chat_id, &reference.job_id) {
            continue;
        }
        // Resolve identity before taking synchronous config/session fences.
        let agent_id = app
            .agents
            .find_agent_id_by_child_chat_id(&reference.chat_id)
            .await;
        let (thread, owner, accepted_receipt) = {
            let session = session_arc.lock().await;
            if session.closed
                || session.chat_id != reference.chat_id
                || !session.delivery_envelope_boundary_open(&pending)
                || !session.pending_deliveries.iter().any(|d| d == &pending)
            {
                continue;
            }
            let Ok(owner) = DeliveryOwner::capture(&session) else {
                continue;
            };
            (
                session.thread.clone(),
                owner,
                receipt_ownership(&session, reference),
            )
        };
        if !owner.allows(&reference.tool_name) {
            continue;
        }
        let Ok(stamp) = capture_current_clearance(app).await else {
            continue;
        };
        let Ok(destination) = ResultDestination::resolve(app, &thread.model, &stamp).await else {
            continue;
        };
        let model = destination.model.clone();
        let customization =
            crate::yaml_configs::customization_registry::customization_generation(&app.gcx);
        let policy_model_id = if thread.model.is_empty() {
            &destination.caps.defaults.chat_default_model
        } else {
            &thread.model
        };
        if super::handlers::instant_settings::with_cache_only_caps(current_tool_authority(
            app,
            &thread,
            policy_model_id,
            agent_id.as_deref(),
            &reference.tool_name,
        ))
        .await
        .is_err()
        {
            continue;
        }
        let snapshot = app
            .runtime
            .tool_jobs
            .get(&reference.chat_id, &reference.job_id);
        let (released, stranded, binding, result) = match snapshot {
            Some(snapshot) => {
                let binding = snapshot.receipt.binding;
                if snapshot.receipt.job_id != reference.job_id
                    || snapshot.revision != reference.revision
                    || binding.chat_id != reference.chat_id
                    || binding.tool_call_id != reference.tool_call_id
                    || binding.tool_name != reference.tool_name
                    || binding.model != reference.model
                    || binding.turn_id != reference.turn_id
                    || !snapshot.status.is_terminal()
                {
                    continue;
                }
                let released = snapshot.result.is_none() && snapshot.result_released;
                let Some(result) = snapshot
                    .result
                    .or_else(|| released.then(|| not_kept_notice(reference, RELEASED_REASON)))
                else {
                    continue;
                };
                (released, false, Some(binding), result)
            }
            None => {
                if settled_job_ids(&*session_arc.lock().await, false).contains(&reference.job_id) {
                    retire_reported_envelopes(app, session_arc).await;
                    continue;
                }
                tracing::warn!(delivery_id = %pending.id, "tool job record no longer kept; landing a not-kept notice");
                (
                    true,
                    true,
                    None,
                    not_kept_notice(reference, STRANDED_REASON),
                )
            }
        };
        let gcx = app.gcx.clone();
        let runtime_binding = binding.clone();
        let reference_for_audit = reference.clone();
        #[cfg(test)]
        let before_audit = tests::before_final_audit();
        let Ok(Ok((messages, stamp))) = tokio::task::spawn_blocking(move || {
            if let Some(binding) = runtime_binding {
                check_execution_scope(&thread, &binding, &stamp)?;
            }
            #[cfg(test)]
            if let Some(before_audit) = before_audit {
                before_audit();
            }
            let result = if released {
                result
            } else {
                match audit_native_result(&gcx, &result, &model) {
                    Ok(()) => result,
                    Err(PathCheckError::Denied(_)) => privacy_refusal_notice(&reference_for_audit),
                    Err(error) => return Err(error.to_string()),
                }
            };
            let messages = format_landing_messages(result, &reference_for_audit);
            if messages.is_empty() {
                return Err("job result empty".to_owned());
            }
            stamp.finish_audit(&gcx)?;
            Ok::<_, String>((messages, stamp))
        })
        .await
        else {
            continue;
        };
        if app
            .agents
            .find_agent_id_by_child_chat_id(&reference.chat_id)
            .await
            != agent_id
        {
            continue;
        }
        let Some((session_owner, mut session)) =
            lock_current_session(app, &reference.chat_id, session_arc).await
        else {
            continue;
        };
        if session.closed
            || !owner.matches(&session)
            || receipt_ownership(&session, reference) != accepted_receipt
            || !session.delivery_envelope_boundary_open(&pending)
            || !session.pending_deliveries.iter().any(|d| d == &pending)
        {
            continue;
        }
        #[cfg(test)]
        tests::landing_hook("before_guard", &session);
        // Preserve the existing Session -> configs lock order (custody rebind
        // and session_runtime). No await or session acquisition in this callback.
        let apply_audit = |config: Option<&crate::subchat::SubchatConfig>| {
            if agent_id.is_some() && !config_allows(config, &reference.tool_name) {
                return false;
            }
            let Ok(_customization_guard) = app.gcx.project_registry_cache.try_read() else {
                return false;
            };
            if app
                .gcx
                .tool_catalog_generations
                .customization
                .load(std::sync::atomic::Ordering::Acquire)
                != customization
            {
                return false;
            }
            let Some(_destination) = destination.try_pin(app) else {
                return false;
            };
            let Some(_privacy) = stamp.try_commit_scope(&app.gcx) else {
                return false;
            };
            let jobs = &app.runtime.tool_jobs;
            let current = match binding.as_ref() {
                Some(binding) => {
                    jobs.background_terminal_refs().iter().any(|current| {
                        current.receipt.job_id == reference.job_id
                            && current.revision == reference.revision
                            && &current.receipt.binding == binding
                    }) && jobs
                        .list(Some(&reference.chat_id))
                        .iter()
                        .any(|(current, available)| {
                            current.receipt.job_id == reference.job_id
                                && current.revision == reference.revision
                                && &current.receipt.binding == binding
                                && *available != released
                                && current.result_released == released
                        })
                }
                None => !jobs.knows(&reference.chat_id, &reference.job_id),
            };
            if !current {
                return false;
            }
            #[cfg(test)]
            tests::landing_hook("compared", &session);
            let mut landed = pending.clone();
            landed.deferred_job = None;
            landed.messages = messages;
            if stranded && settled_job_ids(&session, false).contains(&reference.job_id) {
                landed.messages.clear();
            }
            if released {
                landed.wake = false;
            }
            session.pending_deliveries.retain(|d| d.id != pending.id);
            session.delivery_capacity.notify_waiters();
            session.append_delivery(&landed);
            #[cfg(test)]
            tests::landing_hook("appended", &session);
            true
        };
        let appended = match agent_id.as_deref() {
            Some(id) => app.agent_executions.with_config_read_scope(id, apply_audit),
            None => apply_audit(None),
        };
        if !appended {
            continue;
        }
        session.emit_queue_update();
        session.mark_persisted_runtime_changed();
        let source_root = crate::coordination::scope::session_source_root(&session);
        let notify = session.queue_notify.clone();
        drop(session);
        drop(session_owner);
        super::delivery::persist_delivery_observation(
            app.clone(),
            session_arc.clone(),
            source_root,
            vec![(pending.id.clone(), super::types::DeliveryStatus::Delivered)],
            vec![],
        );
        if pending.wake && !released {
            notify.notify_one();
        }
        #[cfg(test)]
        if tests::lose_landing_ack() {
            return;
        }
        let runtime = app.runtime.tool_jobs.clone();
        let reference = reference.clone();
        tokio::spawn(async move {
            let _ = runtime
                .ack_delivered(&reference.chat_id, &reference.job_id, reference.revision)
                .await;
        });
    }
}

fn privacy_refusal_notice(
    reference: &refact_core::chat_types::DeferredJobRef,
) -> crate::tool_jobs::JobResult {
    let mut message = ChatMessage::new(
        "tool".into(),
        format!("Background tool `{}` finished, but its result was not delivered because an explicit filename is blocked by filename privacy rules. The call was not retried.", reference.tool_name),
    );
    message.tool_call_id = reference.tool_call_id.clone();
    crate::tool_jobs::JobResult {
        had_corrections: false,
        messages: vec![message],
        context_files: vec![],
    }
}

const RELEASED_REASON: &str = "it was released to bound engine memory before it could be delivered";
const STRANDED_REASON: &str = "the engine no longer holds its record";

/// The one notice for "no result will come for this call; it was not retried".
fn not_kept_notice(
    reference: &refact_core::chat_types::DeferredJobRef,
    reason: &str,
) -> crate::tool_jobs::JobResult {
    let mut message = ChatMessage::new(
        "event".into(),
        format!(
            "Background tool `{}` (call `{}`) finished, but its result was not kept: {reason}. The call was not retried.",
            reference.tool_name, reference.tool_call_id
        ),
    );
    message.extra.insert(
        "event".into(),
        serde_json::json!({
            "subkind": "system_notice",
            "source": "tool_job.completed",
            "payload": {
                "actor": "tool_completion",
                "job_id": reference.job_id,
                "result_released": true,
                "tool_call_id": reference.tool_call_id,
            },
        }),
    );
    crate::tool_jobs::JobResult {
        had_corrections: false,
        messages: vec![message],
        context_files: vec![],
    }
}

const ORPHAN_NOTICE_SOURCE: &str = "tool_job.orphaned";
const ORPHAN_NOTICE_MAX_CALLS: usize = 20;
const ORPHAN_NOTICE_MAX_FIELD: usize = 80;

struct OrphanReceipt {
    job_id: String,
    tool_name: String,
    tool_call_id: String,
}

fn bounded(text: &str) -> String {
    if text.chars().count() <= ORPHAN_NOTICE_MAX_FIELD {
        return text.to_string();
    }
    let mut cut = text
        .chars()
        .take(ORPHAN_NOTICE_MAX_FIELD)
        .collect::<String>();
    cut.push('…');
    cut
}

fn orphan_receipts(app: &AppState, session: &super::types::ChatSession) -> Vec<OrphanReceipt> {
    let settled = settled_job_ids(session, true);
    let mut orphans = Vec::new();
    let mut reported = std::collections::HashSet::new();
    for message in &session.messages {
        let Some(meta) = message.extra.get("tool_job") else {
            continue;
        };
        let (Some(job_id), Some(tool_call_id), Some(tool_name)) = (
            meta["job_id"].as_str(),
            meta["tool_call_id"].as_str(),
            meta["tool_name"].as_str(),
        ) else {
            continue;
        };
        if message.role != "tool"
            || meta["status"] != "accepted"
            || message.tool_call_id != tool_call_id
            || settled.contains(job_id)
            || reported.contains(job_id)
            || app.runtime.tool_jobs.knows(&session.chat_id, job_id)
        {
            continue;
        }
        reported.insert(job_id);
        orphans.push(OrphanReceipt {
            job_id: job_id.to_string(),
            tool_name: tool_name.to_string(),
            tool_call_id: tool_call_id.to_string(),
        });
    }
    orphans
}

/// Jobs the chat already has a result, a not-kept notice or an orphan report for.
fn settled_job_ids(
    session: &super::types::ChatSession,
    include_queued: bool,
) -> std::collections::HashSet<String> {
    let mut settled = std::collections::HashSet::new();
    let pending = session
        .pending_deliveries
        .iter()
        .filter(|_| include_queued)
        .flat_map(|delivery| delivery.messages.iter());
    for message in session.messages.iter().chain(pending) {
        if let Some(job_id) = message
            .extra
            .get("tool_job_result")
            .and_then(|value| value["job_id"].as_str())
        {
            settled.insert(job_id.to_string());
        }
        if message
            .extra
            .get("event")
            .is_some_and(|event| event["source"] == ORPHAN_NOTICE_SOURCE)
        {
            for job_id in message.extra["event"]["payload"]["job_ids"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
            {
                settled.insert(job_id.to_string());
            }
        }
    }
    settled
}

fn orphan_notice(orphans: &[OrphanReceipt]) -> ChatMessage {
    let mut calls = orphans
        .iter()
        .take(ORPHAN_NOTICE_MAX_CALLS)
        .map(|orphan| {
            format!(
                "`{}` (call `{}`)",
                bounded(&orphan.tool_name),
                bounded(&orphan.tool_call_id)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    if orphans.len() > ORPHAN_NOTICE_MAX_CALLS {
        calls.push_str(&format!(
            " and {} more",
            orphans.len() - ORPHAN_NOTICE_MAX_CALLS
        ));
    }
    let mut message = ChatMessage::new(
        "event".into(),
        format!(
            "These background tool calls have no result: the engine restarted or the result was not kept. They were not retried: {calls}."
        ),
    );
    message.extra.insert(
        "event".into(),
        serde_json::json!({
            "subkind": "system_notice",
            "source": ORPHAN_NOTICE_SOURCE,
            "payload": {
                "actor": "tool_completion",
                "job_ids": orphans.iter().map(|orphan| orphan.job_id.as_str()).collect::<Vec<_>>(),
            },
        }),
    );
    message
}

pub(crate) async fn report_orphan_receipts(
    app: &AppState,
    session_arc: &Arc<tokio::sync::Mutex<super::types::ChatSession>>,
) {
    let (chat_id, orphans) = {
        let session = session_arc.lock().await;
        if session.closed {
            return;
        }
        (session.chat_id.clone(), orphan_receipts(app, &session))
    };
    if !orphans.is_empty() {
        deliver_orphan_notice(app, &chat_id, &orphans).await;
    }
    retire_reported_envelopes(app, session_arc).await;
}

/// Envelopes whose job the runtime does not know can land nothing new once the
/// chat holds a landed orphan report or not-kept notice for that job.
async fn retire_reported_envelopes(
    app: &AppState,
    session_arc: &Arc<tokio::sync::Mutex<super::types::ChatSession>>,
) {
    let (retired, source_root) = {
        let mut session = session_arc.lock().await;
        if session.closed {
            return;
        }
        let settled = settled_job_ids(&session, false);
        let stale = session
            .pending_deliveries
            .iter()
            .filter_map(|delivery| {
                let reference = delivery.deferred_job.as_ref()?;
                (settled.contains(&reference.job_id)
                    && !app
                        .runtime
                        .tool_jobs
                        .knows(&reference.chat_id, &reference.job_id))
                .then(|| delivery.id.clone())
            })
            .collect::<Vec<_>>();
        let retired = stale
            .into_iter()
            .filter(|id| session.update_pending_delivery(id, None, true).is_ok())
            .map(|id| (id, super::types::DeliveryStatus::Failed))
            .collect::<Vec<_>>();
        (
            retired,
            crate::coordination::scope::session_source_root(&session),
        )
    };
    if retired.is_empty() {
        return;
    }
    super::delivery::persist_delivery_observation(
        app.clone(),
        session_arc.clone(),
        source_root,
        retired,
        vec![],
    );
}

async fn deliver_orphan_notice(app: &AppState, chat_id: &str, orphans: &[OrphanReceipt]) {
    let mut ids = orphans
        .iter()
        .map(|orphan| orphan.job_id.as_str())
        .collect::<Vec<_>>();
    ids.sort_unstable();
    let digest = {
        use sha2::Digest;
        hex::encode(sha2::Sha256::digest(ids.join("\n").as_bytes()))
    };
    let delivery = super::types::PendingDelivery::with_id(
        format!("{ORPHAN_NOTICE_SOURCE}:{digest}"),
        vec![orphan_notice(orphans)],
        super::types::PushMode::Append,
        ORPHAN_NOTICE_SOURCE,
        false,
    );
    if let Err(error) =
        super::delivery::deliver_to_open_chat_with_receipt(app.clone(), chat_id, delivery).await
    {
        tracing::warn!(%chat_id, %error, "orphaned tool job notice not delivered");
    }
}

pub(crate) fn receipt_message(receipt: &JobReceipt) -> ChatMessage {
    let mut message = ChatMessage::new("tool".into(), format!("Accepted background tool job {}; execution is not complete. The result will arrive automatically in this chat and start your next turn, so do not poll for it and do not replay the invocation.", receipt.job_id));
    message.tool_call_id = receipt.binding.tool_call_id.clone();
    message.extra.insert(
        "tool_job".into(),
        metadata(receipt, JobStatus::Accepted, 1, false),
    );
    // None is deliberate: admission is not execution success.
    message.tool_failed = None;
    message
}
