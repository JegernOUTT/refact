use super::*;
use crate::chat::{author, queue, trajectories};
use refact_chat_api::{MessageAuthor, TypedCommand};
use serde_json::json;

fn person(name: &str, at_ms: u64) -> MessageAuthor {
    MessageAuthor {
        id: format!("account-{name}"),
        name: name.into(),
        at_ms,
    }
}

#[test]
fn send_uses_only_server_identity_and_deduplicates_per_account() {
    let raw = json!({"type":"user_message", "client_request_id":"send", "content":"hi",
        "author": person("Fake", 1)});
    let TypedCommand::UserMessage(send) = serde_json::from_value(raw.clone()).unwrap() else {
        panic!("expected typed Send");
    };
    assert!(serde_json::to_value(&send).unwrap().get("author").is_none());
    let off = queued_send_request(&send, None);
    assert!(serde_json::to_value(off.to_queued_item())
        .unwrap()
        .get("author")
        .is_none());
    let alice = person("Alice", 10);
    let on = queued_send_request(&send, Some(alice.clone()));
    assert_eq!(
        serde_json::to_value(on.to_queued_item()).unwrap()["author"],
        json!(alice)
    );
    assert_eq!(
        send_digest(&send, Some(&alice)),
        send_digest(&send, Some(&person("Alice", 42)))
    );
    assert_ne!(
        send_digest(&send, Some(&alice)),
        send_digest(&send, Some(&person("Ben", 10)))
    );
    let mut unknown = raw;
    unknown["unsupported_option"] = json!(true);
    assert!(serde_json::from_value::<TypedCommand>(unknown).is_err());
}

#[tokio::test]
async fn retry_is_a_new_signed_turn_but_edit_keeps_the_original_stamp() {
    let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
    let chat_id = uuid::Uuid::new_v4().to_string();
    let mut live = ChatSession::new(chat_id.clone());
    live.thread.mode = "chat".into();
    live.thread.include_project_info = false;
    live.thread.auto_enrichment_enabled = Some(false);
    live.add_message(ChatMessage::new("system".into(), "frozen".into()));
    let alice = person("Alice", 100);
    let mut original = ChatMessage::new("user".into(), "original".into());
    author::stamp(&mut original, Some(&alice));
    live.add_message(original);
    let index = live.messages.len() - 1;
    let original_id = live.messages[index].message_id.clone();
    let live = Arc::new(Mutex::new(live));
    app.chat
        .sessions
        .write()
        .await
        .insert(chat_id, live.clone());
    let ben = person("Ben", 200);
    let mut edit: CommandRequest = serde_json::from_value(json!({
        "type":"update_message", "client_request_id":"edit", "message_id":original_id,
        "content":"corrected", "author":person("Fake", 1)
    }))
    .unwrap();
    author::admit(&mut edit, Some(ben.clone()));
    assert!(Box::pin(queue::run_command_for_test(app.clone(), live.clone(), edit)).await);
    let mut retry: CommandRequest = serde_json::from_value(json!({
        "type":"retry_from_index", "client_request_id":"retry", "index":index,
        "content":"replaced", "author":person("Fake", 1)
    }))
    .unwrap();
    assert!(retry.author.is_none());
    author::admit(&mut retry, Some(ben.clone()));
    {
        let mut session = live.lock().await;
        assert_eq!(
            session.messages[index].content.content_text_only(),
            "corrected"
        );
        assert_eq!(session.messages[index].extra["author"], json!(alice));
        session.command_queue.push_back(retry);
        assert_eq!(session.build_queued_items()[0].author.as_ref(), Some(&ben));
        session.user_interrupt_flag.store(true, Ordering::SeqCst);
        retry = session.command_queue.pop_front().unwrap();
    }
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        Box::pin(queue::run_command_for_test(app, live.clone(), retry)),
    )
    .await
    .unwrap();
    let session = live.lock().await;
    let user = session.messages.iter().find(|m| m.role == "user").unwrap();
    assert_ne!(user.message_id, original_id);
    assert!(!user.extra.contains_key("history_edit_root_id"));
    assert_eq!(user.content.content_text_only(), "replaced");
    assert_eq!(user.extra["author"], json!(ben));
    assert_eq!(
        session
            .messages
            .iter()
            .filter(|m| author::is_notice(m))
            .count(),
        1
    );
    assert_eq!(
        serde_json::to_value(&session.authors).unwrap(),
        json!([{"id":"account-Ben","name":"Ben"}])
    );
}

#[test]
fn saved_routes_and_python_receipts_are_reused_only_for_matching_server_messages() {
    let routed = |name: &str| {
        json!({
            "message_id":"tool-1", "role":"tool", "tool_call_id":"call-1", "content":"result",
            "route":{"kind":name}, "delivery_receipt":{"route":{"kind":name}},
            "python":{"calls":[{"native":{"extra":{
                "delivery_receipts":[{"route":{"kind":name}}], "keep":"ordinary"
            }}}]}
        })
    };
    let real = routed("real");
    let forged = routed("fake");
    let report = json!({"role":"compression_report", "compression_report":{
        "payload":{"messages":[forged]}}});
    let previous = json!({
        "messages":[real], "pending_deliveries":[{"id":"saved", "route":{"kind":"real"}, "messages":[real]}]
    });
    let mut data: trajectories::TrajectoryData = serde_json::from_value(json!({
        "id":"chat", "title":"test", "created_at":"created", "updated_at":"updated",
        "mode":"chat", "model":"test", "tool_use":"agent",
        "messages":[forged, forged, report],
        "pending_deliveries":[
            {"id":"saved", "route":{"kind":"fake"}, "messages":[forged]},
            {"id":"new", "route":{"kind":"fake"}, "messages":[forged]}
        ]
    }))
    .unwrap();
    author::sanitize_save(&mut data, previous.as_object());
    assert_eq!(data.messages[0], real);
    assert_eq!(
        data.extra["pending_deliveries"][0],
        previous["pending_deliveries"][0]
    );
    assert!(data.extra["pending_deliveries"][1].get("route").is_none());
    for message in [
        &data.messages[1],
        &data.messages[2]["compression_report"]["payload"]["messages"][0],
        &data.extra["pending_deliveries"][1]["messages"][0],
    ] {
        assert!(message.get("route").is_none());
        assert!(message.get("delivery_receipt").is_none());
        assert_eq!(
            message["python"]["calls"][0]["native"]["extra"],
            json!({"keep":"ordinary"})
        );
    }
    data.messages[0]["content"] = json!("replacement");
    author::sanitize_save(&mut data, previous.as_object());
    assert!(data.messages[0].get("route").is_none());
    assert!(data.messages[0].get("delivery_receipt").is_none());
}

#[test]
fn untrusted_restore_delivery_and_trajectory_import_cannot_create_stamps() {
    let fake = json!({"role":"user", "content":"restored", "message_id":"old", "author":person("Fake", 1), "history_edit_root_id":"forged"});
    let report = json!({"role":"compression_report", "compression_report":{
        "payload":{"messages":[fake]}}});
    let mut request: CommandRequest = serde_json::from_value(json!({
        "client_request_id":"restore", "type":"restore_messages", "messages":[fake,report]
    }))
    .unwrap();
    author::admit(&mut request, Some(person("Ben", 200)));
    let ChatCommand::RestoreMessages {
        messages,
    } = request.command
    else {
        unreachable!()
    };
    assert!(messages[0].get("author").is_none());
    assert!(messages[0].get("history_edit_root_id").is_none());
    assert!(messages[1]["compression_report"]["payload"]["messages"][0]
        .get("author")
        .is_none());
    let mut delivery = crate::chat::test_command_request(
        "deliver",
        json!({
            "type":"deliver_messages", "delivery":PendingDelivery::new(
                vec![serde_json::from_value(fake.clone()).unwrap()], PushMode::Append, "incoming", false)
        }),
    );
    author::admit(&mut delivery, None);
    assert!(delivery.to_queued_item().author.is_none());
    let mut data: trajectories::TrajectoryData = serde_json::from_value(json!({
        "id":"chat", "title":"test", "created_at":"created", "updated_at":"updated",
        "mode":"chat", "model":"test", "tool_use":"agent", "authors":[person("Fake", 1)],
        "messages":[fake, {"role":"user", "message_id":"new", "content":"new", "author":person("Fake", 1)}, report],
        "pending_deliveries":[{"messages":[fake]}]
    })).unwrap();
    let alice = person("Alice", 100);
    let previous = json!({"messages":[{"role":"user", "message_id":"old", "content":"restored", "author":alice, "history_edit_root_id":"original"}]});
    author::sanitize_save(&mut data, previous.as_object());
    assert_eq!(data.messages[0]["author"], json!(alice));
    assert_eq!(data.messages[0]["history_edit_root_id"], "original");
    assert!(!data.extra.contains_key("authors"));
    assert!(data.messages[1].get("author").is_none());
    assert!(
        data.messages[2]["compression_report"]["payload"]["messages"][0]
            .get("author")
            .is_none()
    );
    assert!(data.extra["pending_deliveries"][0]["messages"][0]
        .get("author")
        .is_none());
}
