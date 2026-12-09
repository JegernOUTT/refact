//! Relocated from `refact-lsp`'s `src/scheduler/delivery.rs` tests: notifier delivery goes through
//! the notifier integrations, which live in this crate.

use std::sync::Arc;

use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::sync::Mutex as AMutex;

use crate::app_state::AppState;
use crate::scheduler::delivery::deliver;
use crate::scheduler::{Action, AgentTarget, CronRunRecord, Delivery, Job, Trigger};

fn command_job(delivery: Delivery) -> Job {
    Job {
        id: "delivery-job".to_string(),
        description: "Deliver frogs".to_string(),
        enabled: true,
        durable: false,
        created_at_ms: 1_000,
        recurring: true,
        trigger: Trigger::Cron {
            expr: "*/5 * * * *".to_string(),
            tz: None,
        },
        action: Action::Command {
            argv: vec!["printf".to_string(), "frogs".to_string()],
            target: AgentTarget::ExistingChat {
                chat_id: "chat-1".to_string(),
            },
            cwd: None,
            env: None,
            timeout_secs: None,
        },
        delivery,
        push: Default::default(),
        last_fired_at_ms: Some(2_000),
        fire_count: 2,
        last_status: Some("fired".to_string()),
        last_error: None,
        last_delivery_error: None,
        recent_runs: vec![CronRunRecord {
            at_ms: 2_000,
            status: "fired".to_string(),
            error: None,
        }],
        paused_at_ms: None,
        trigger_at_ms: None,
        auto_expire_after_ms: crate::scheduler::DEFAULT_RECURRING_AUTO_EXPIRE_AFTER_MS,
        retry_attempts: 0,
    }
}

#[tokio::test]
async fn notifier_delivery_posts_to_configured_telegram() {
    let temp = tempfile::tempdir().unwrap();
    let received = Arc::new(AMutex::new(Vec::<Value>::new()));
    let handler_received = received.clone();
    let router = Router::new().route(
        "/botsecret-token/sendMessage",
        post(move |Json(body): Json<Value>| {
            let handler_received = handler_received.clone();
            async move {
                handler_received.lock().await.push(body);
                axum::http::StatusCode::OK
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = axum::Server::from_tcp(listener.into_std().unwrap())
        .unwrap()
        .serve(router.into_make_service());
    let server_task = tokio::spawn(server);
    let gcx = crate::global_context::tests::make_test_gcx().await;
    *gcx.documents_state.workspace_folders.lock().unwrap() =
        vec![crate::files_correction::canonicalize_normalized_path(
            temp.path().to_path_buf(),
        )];
    let config_dir = temp.path().join(".refact").join("integrations.d");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("notifier_telegram.yaml"),
        format!(
            "bot_token: secret-token\ndefault_chat_id: default-chat\napi_base_for_test: http://127.0.0.1:{port}\n"
        ),
    )
    .unwrap();
    let app = AppState::from_gcx(gcx).await;
    let job = command_job(Delivery::Notifier {
        integration_id: "notifier_telegram".to_string(),
        target: Some("target-chat".to_string()),
    });

    deliver(&app, &job, "hello notifier").await.unwrap();

    let received = received.lock().await;
    assert_eq!(received.len(), 1);
    assert_eq!(received[0]["chat_id"], json!("target-chat"));
    assert_eq!(received[0]["text"], json!("hello notifier"));
    server_task.abort();
}
