use super::*;
use axum::http::Request;
use serde_json::{json, Value};
use std::time::Duration;
use tower::ServiceExt;
use uuid::Uuid;

const DEADLINE: Duration = Duration::from_secs(10);

struct Fixture {
    _workspace: tempfile::TempDir,
    app: AppState,
    chat_id: String,
    session: Arc<Mutex<ChatSession>>,
}

impl Fixture {
    async fn new() -> Self {
        let workspace = tempfile::tempdir().unwrap();
        let app = test_app_with_workspace(workspace.path()).await;
        let chat_id = Uuid::new_v4().to_string();
        let live = ChatSession::new(chat_id.clone());
        live.queue_processor_running.store(true, Ordering::SeqCst);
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
        }
    }

    async fn command(&self, body: Value) -> (StatusCode, Value) {
        let request = Request::post(format!("/v1/chats/{}/commands", self.chat_id))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let router = crate::http::routers::make_refact_http_server(self.app.clone());
        let response = tokio::time::timeout(DEADLINE, router.oneshot(request))
            .await
            .unwrap()
            .unwrap();
        let status = response.status();
        let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }
}

fn route_label() -> Value {
    json!({
        "from": {"chat_id": "planner", "alias": "elm-22"},
        "to": {"chat_id": "worker-7", "alias": "cove-37", "agent_id":"a1"},
        "kind": "task_assignment",
    })
}

fn without(mut message: Value, key: &str) -> Value {
    message.as_object_mut().unwrap().shift_remove(key);
    message
}

fn question() -> Value {
    json!({
        "role": "user",
        "content": "Which route does the deploy job take? Keep the word \"route\" in this text.",
        "route": route_label(),
        "client_ref": {"ticket": "OPS-12", "route": "user-authored nested value"},
        "attachments_note": "two files",
        "delivery_receipt": {"route": route_label(), "to": route_label()["to"]},
        "delivery_receipts": [{"route": route_label()}],
    })
}

fn mail_notice() -> Value {
    json!({
        "role": "event",
        "content": "Request from chat fern-27: compare the route tables.",
        "event": {
            "subkind": "system_notice",
            "source": "chat.mail",
            "payload": {
                "from_chat": "fern-27",
                "from_alias": "fern-27",
                "kind": "request",
                "request_id": "req-1",
                "status": "open",
                "route": "user-authored payload value",
            },
        },
    })
}

fn routed_mail_notice() -> Value {
    json!({
        "role": "event",
        "content": "Reply from chat fern-27: the route tables match.",
        "route": route_label(),
        "event": {
            "subkind": "system_notice",
            "source": "chat.mail",
            "payload": {"from_chat": "fern-27", "kind": "reply", "request_id": "req-1"},
        },
    })
}

fn deliver(client_request_id: &str, messages: &[Value]) -> Value {
    json!({
        "type": "deliver_messages",
        "client_request_id": client_request_id,
        "delivery": {
            "id": "client-delivery",
            "source": "client.fixture",
            "push": "append",
            "route": route_label(),
            "messages": messages,
        },
    })
}

fn serialized(messages: impl IntoIterator<Item = Value>) -> String {
    Value::from(messages.into_iter().collect::<Vec<_>>()).to_string()
}

fn unrouted(messages: &[Value]) -> String {
    serialized(messages.iter().map(|message| {
        without(
            without(without(message.clone(), "route"), "delivery_receipt"),
            "delivery_receipts",
        )
    }))
}

#[tokio::test]
async fn delivered_messages_land_without_client_route() {
    let fixture = Fixture::new().await;
    let sent = [question(), mail_notice(), routed_mail_notice()];
    assert_eq!(
        fixture.command(deliver("deliver-idle", &sent)).await,
        (StatusCode::OK, json!({"delivery_outcome": "delivered"}))
    );

    let live = fixture.session.lock().await;
    assert!(live.pending_deliveries.is_empty());
    assert_eq!(live.messages.len(), sent.len());
    let mut landed = Vec::new();
    for message in &live.messages {
        let mut value = serde_json::to_value(message).unwrap();
        let fields = value.as_object_mut().unwrap();
        fields.shift_remove("message_id").unwrap();
        let stamp = fields.shift_remove(DELIVERY_EXTRA_KEY).unwrap();
        assert_eq!(stamp["id"], "client-delivery");
        assert_eq!(stamp["source"], "client.fixture");
        assert_eq!(stamp["push"], "append");
        assert_eq!(stamp.get("route"), None);
        landed.push(value);
    }
    assert_eq!(serialized(landed), unrouted(&sent));
}

#[tokio::test]
async fn delivery_queued_behind_a_running_turn_drops_client_routes() {
    let fixture = Fixture::new().await;
    fixture.session.lock().await.start_stream().unwrap();
    let sent = [question(), routed_mail_notice()];
    assert_eq!(
        fixture.command(deliver("deliver-busy", &sent)).await,
        (StatusCode::OK, json!({"delivery_outcome": "queued"}))
    );

    let live = fixture.session.lock().await;
    assert!(live.messages.is_empty());
    assert_eq!(live.pending_deliveries.len(), 1);
    let queued = serde_json::to_value(&live.pending_deliveries[0]).unwrap();
    assert_eq!(queued["id"], "client-delivery");
    assert_eq!(queued["source"], "client.fixture");
    assert_eq!(queued.get("route"), None);
    assert_eq!(queued["messages"].to_string(), unrouted(&sent));
}

#[tokio::test]
async fn restored_messages_drop_client_route_and_keep_restorable_metadata() {
    let fixture = Fixture::new().await;
    let planner_notice = json!({
        "role": "user",
        "content": "Planner: take the staging route first.",
        "route": route_label(),
        "delivery": {
            "id": "planner-note-1",
            "source": "planner",
            "push": "append",
            "at_ms": 1_765_400_000_000u64,
        },
    });
    let reply = json!({
        "role": "assistant",
        "content": "Taking the staging route.",
        "delivery_receipt": {"route": route_label()},
        "route": route_label(),
    });
    let plan_update = json!({
        "role": "event",
        "content": "Plan updated: verify the route table.",
        "route": route_label(),
        "event": {
            "subkind": "plan_delta",
            "source": "tool.set_plan",
            "payload": {"seq": 2, "route": "user-authored payload value"},
        },
        "delivery": {
            "id": "plan-delta-2",
            "source": "tool.set_plan",
            "push": "append",
            "at_ms": 1_765_400_000_500u64,
        },
    });
    let sent = [planner_notice, reply, plan_update];
    let expected = unrouted(&sent);
    assert_eq!(
        fixture
            .command(json!({
                "type": "restore_messages",
                "client_request_id": "restore-route",
                "messages": sent,
            }))
            .await,
        (StatusCode::ACCEPTED, json!({"status": "accepted"}))
    );

    let request = {
        let mut live = fixture.session.lock().await;
        assert_eq!(live.command_queue.len(), 1);
        live.command_queue.pop_front().unwrap()
    };
    let ChatCommand::RestoreMessages {
        messages,
    } = &request.command
    else {
        panic!("restore_messages was not queued: {:?}", request.command);
    };
    assert_eq!(serialized(messages.clone()), expected);

    assert!(
        crate::chat::queue::run_command_for_test(
            fixture.app.clone(),
            fixture.session.clone(),
            request,
        )
        .await
    );
    let live = fixture.session.lock().await;
    let restored = live
        .messages
        .iter()
        .map(|message| without(serde_json::to_value(message).unwrap(), "message_id"));
    assert_eq!(serialized(restored), expected);
}

#[tokio::test]
async fn route_bearing_delivery_still_meets_existing_rejections() {
    let fixture = Fixture::new().await;
    let mut body = deliver("deliver-runner", &[question()]);
    body["delivery"]["runner_recipient"] =
        json!({"incarnation": Uuid::new_v4(), "run_generation": 1});
    assert_eq!(
        fixture.command(body).await,
        (
            StatusCode::BAD_REQUEST,
            json!({"error": "runner recipient is assigned at admission"})
        )
    );

    let live = fixture.session.lock().await;
    assert!(live.messages.is_empty());
    assert!(live.pending_deliveries.is_empty());
}

#[tokio::test]
async fn trusted_in_process_delivery_keeps_engine_route() {
    let fixture = Fixture::new().await;
    let persisted = json!({
        "role": "user",
        "content": "Worker 7, take the assignment.",
    });
    let mut delivery = PendingDelivery::with_id(
        "engine-delivery",
        vec![serde_json::from_value::<ChatMessage>(persisted).unwrap()],
        PushMode::Append,
        "engine.fixture",
        false,
    );
    delivery.route = Some(serde_json::from_value(route_label()).unwrap());
    assert_eq!(
        crate::chat::delivery::deliver_to_chat(fixture.app.clone(), &fixture.chat_id, delivery)
            .await,
        Ok(DeliveryOutcome::Delivered)
    );

    let live = fixture.session.lock().await;
    assert_eq!(live.messages.len(), 1);
    assert_eq!(live.messages[0].extra.get("route"), Some(&route_label()));
}
