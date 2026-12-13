use super::*;
use axum::http::Request;
use serde_json::{json, Value};
use std::time::Duration;
use tower::ServiceExt;
use uuid::Uuid;

use refact_apps_core::context::{self, Ticket};
use crate::supervision::authority::{chat_is_supervised, test_native_job_owner};
use crate::chat::app_context;
const DEADLINE: Duration = Duration::from_secs(10);
const SEND_ID: &str = "send";

struct Fixture {
    _workspace: tempfile::TempDir,
    app: AppState,
    chat_id: String,
    session: Arc<Mutex<ChatSession>>,
    events: broadcast::Receiver<Arc<String>>,
}

impl Fixture {
    async fn new() -> Self {
        let workspace = tempfile::tempdir().unwrap();
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        *app.workspace
            .documents_state
            .workspace_folders
            .lock()
            .unwrap() = vec![workspace.path().to_path_buf()];
        let chat_id = Uuid::new_v4().to_string();
        let live = ChatSession::new(chat_id.clone());
        // Observe admission without running the queued turn or reading a stale trajectory.
        live.queue_processor_running.store(true, Ordering::SeqCst);
        let events = live.event_tx.subscribe();
        let session = Arc::new(Mutex::new(live));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.clone(), session.clone());
        Self {
            _workspace: workspace,
            app,
            chat_id,
            session,
            events,
        }
    }

    fn router(&self) -> axum::Router {
        crate::http::routers::make_refact_http_server(self.app.clone())
    }

    fn request(&self, body: Value) -> Request<Body> {
        Request::post(format!("/v1/chats/{}/commands", self.chat_id))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    async fn send(&self, body: Value) -> (StatusCode, Value) {
        let response = tokio::time::timeout(DEADLINE, self.router().oneshot(self.request(body)))
            .await
            .unwrap()
            .unwrap();
        response_json(response).await
    }

    fn stage_context(&self) -> Vec<String> {
        vec![context::store()
            .insert(
                Ticket {
                    app_id: Uuid::new_v4(),
                    view_id: Uuid::new_v4(),
                    chat_id: self.chat_id.clone(),
                    binding_id: Uuid::new_v4(),
                    revision: "fixture".into(),
                    label: "Fixture".into(),
                    text: "local test context".into(),
                    captured_at: "fixture".into(),
                },
                Instant::now(),
            )
            .unwrap()]
    }

    fn assert_context_unclaimed(&self, ids: &[String]) {
        context::store()
            .claim(&self.chat_id, "probe", ids, Instant::now())
            .unwrap();
        app_context::release(&self.chat_id, "probe");
    }

    fn user_message(&self, id: &str, ids: &[String]) -> Value {
        json!({
            "type":"user_message", "client_request_id":id, "content":"hello",
            "app_context_ids":ids,
        })
    }

    fn queued(&self) -> Value {
        json!({"status":"queued", "client_request_id":SEND_ID})
    }

    fn duplicate(&self) -> Value {
        json!({"status":"duplicate", "disposition":"accepted", "client_request_id":SEND_ID})
    }

    fn acks(&mut self) -> Vec<(String, bool, Option<Value>)> {
        let mut acks = Vec::new();
        loop {
            match self.events.try_recv() {
                Ok(event) => {
                    if let ChatEvent::Ack {
                        client_request_id,
                        accepted,
                        result,
                    } = serde_json::from_str::<EventEnvelope>(&event).unwrap().event
                    {
                        acks.push((client_request_id, accepted, result));
                    }
                }
                Err(broadcast::error::TryRecvError::Empty) => return acks,
                Err(error) => panic!("unexpected SSE receive error: {error}"),
            }
        }
    }
}

async fn response_json(response: axum::response::Response) -> (StatusCode, Value) {
    let status = response.status();
    let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

fn assert_pending_admission(live: &ChatSession) {
    assert!(live.command_queue.is_empty());
    assert!(live.command_enqueued_at.is_empty());
    assert!(!live.has_seen_request(SEND_ID));
    assert_eq!(live.native_commands_in_flight.load(Ordering::SeqCst), 0);
}

fn assert_one_admission(live: &ChatSession, id: &str) {
    assert_eq!(live.command_queue.len(), 1);
    assert_eq!(live.command_queue[0].client_request_id, id);
    assert!(live.command_enqueued_at.contains_key(id));
    assert!(live.has_seen_request(id));
}

#[tokio::test]
async fn paperclip_file_only_send_requires_this_chats_complete_file_and_preserves_receipt_identity()
{
    let fixture = Fixture::new().await;
    let bytes = b"local data";
    let path =
        crate::chat::attachment_store::save_bytes(&fixture.app, &fixture.chat_id, "txt", bytes)
            .await
            .unwrap();
    let body = json!({"type":"user_message", "client_request_id":SEND_ID, "content":"",
        "attachments":[{"type":"attachment", "path":path, "name":"notes.txt", "mime":"text/plain", "bytes":bytes.len()}]});
    let mut missing = body.clone();
    missing["attachments"][0]["path"] = json!(format!("attachment-{}.txt", "0".repeat(64)));
    let (status, error) = fixture.send(missing).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["code"], "invalid_content");
    assert_pending_admission(&*fixture.session.lock().await);
    assert_eq!(
        fixture.send(body.clone()).await,
        (StatusCode::ACCEPTED, fixture.queued())
    );
    assert_eq!(
        fixture.send(body.clone()).await,
        (StatusCode::OK, fixture.duplicate())
    );
    let mut changed = body;
    changed["attachments"][0]["link_only"] = json!(true);
    assert_eq!(fixture.send(changed).await.0, StatusCode::CONFLICT);
    let live = fixture.session.lock().await;
    assert_one_admission(&live, SEND_ID);
    let mut queued = live.command_queue[0].clone();
    assert_eq!(queued.to_queued_item().preview, "[1 attachment]");
    let ChatCommand::UserMessage {
        content, ..
    } = &mut queued.command
    else {
        panic!()
    };
    *content = json!("summarize");
    assert_eq!(queued.to_queued_item().preview, "[1 attachment] summarize");
    assert!(queued.to_queued_item().content.is_empty());
}

#[tokio::test]
async fn no_registration_accepts_then_deduplicates_identical_input_only() {
    let mut fixture = Fixture::new().await;
    let body = fixture.user_message(SEND_ID, &[]);
    assert_eq!(
        fixture.send(body.clone()).await,
        (StatusCode::ACCEPTED, fixture.queued())
    );
    assert_eq!(
        fixture.send(body.clone()).await,
        (StatusCode::OK, fixture.duplicate())
    );
    let mut different = body;
    different["content"] = json!("different text under the same id");
    let (status, conflict) = fixture.send(different).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(conflict["code"], "request_id_conflict");
    let live = fixture.session.clone().try_lock_owned().unwrap();
    assert_one_admission(&live, SEND_ID);
    assert_eq!(
        fixture.acks(),
        [
            (SEND_ID.to_owned(), true, Some(fixture.queued())),
            (SEND_ID.to_owned(), true, Some(json!({"duplicate":true}))),
        ]
    );
}

#[tokio::test]
async fn invalid_guard_content_full_and_duplicate_have_no_admission_side_effects() {
    let mut fixture = Fixture::new().await;
    let (_fence, _owner) = test_native_job_owner(&fixture.chat_id);
    let ids = fixture.stage_context();
    {
        let mut live = fixture.session.clone().lock_owned().await;
        live.test_queue_capacity = Some(0);
        live.remember_accepted_request(&"duplicate".to_owned());
    }

    let mut guarded = fixture.user_message("guarded", &ids);
    guarded["native_approval_guard"] =
        json!({"project_root":"fixture", "engine_identity":"fixture", "source_version":"fixture"});
    let (status, response) = fixture.send(guarded).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(response["code"], "invalid_command");

    let mut invalid = fixture.user_message("invalid", &ids);
    invalid["client_message_id"] = json!("");
    let content_error = "client_message_id must be non-empty when provided";
    assert_eq!(
        fixture.send(invalid).await,
        (
            StatusCode::BAD_REQUEST,
            json!({"status":"invalid_content", "code":"invalid_content", "client_request_id":"invalid".to_owned(), "error":content_error})
        )
    );
    let full = json!({"status":"queue_full", "code":"queue_full", "error":"queue full", "client_request_id":"full".to_owned()});
    assert_eq!(
        fixture.send(fixture.user_message("full", &ids)).await,
        (StatusCode::TOO_MANY_REQUESTS, full.clone())
    );
    let (status, conflict) = fixture.send(fixture.user_message("duplicate", &ids)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(conflict["code"], "request_id_conflict");
    assert_eq!(conflict["client_request_id"], "duplicate".to_owned());

    assert_eq!(fixture.acks(), [("full".to_owned(), false, Some(full))]);
    let live = fixture.session.clone().try_lock_owned().unwrap();
    assert_pending_admission(&live);
    for request_id in ["guarded", "invalid", "full"] {
        assert!(
            !live.has_seen_request(request_id),
            "rejected request {request_id} must not enter dedup"
        );
    }
    assert!(chat_is_supervised(&fixture.chat_id).unwrap());
    fixture.assert_context_unclaimed(&ids);
}
