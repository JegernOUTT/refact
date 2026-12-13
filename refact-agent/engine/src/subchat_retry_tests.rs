use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use indexmap::IndexMap;
use refact_privacy::PolicyLoad;
use tokio_util::task::AbortOnDropHandle;

use crate::app_state::AppState;
use crate::call_validation::{ChatMessage, ReasoningEffort};
use crate::caps::{BaseModelRecord, ChatModelRecord, CodeAssistantCaps};
use crate::chat::generation_retry_fixture::serve_statuses;
use crate::llm::{WireFormat, params::CacheControl};

async fn run_subchat(status: u16) -> (usize, String) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let body = match status {
        401 => r#"{"error":{"message":"invalid api key"}}"#,
        503 => r#"{"error":{"message":"temporarily unavailable"}}"#,
        _ => unreachable!(),
    };
    let (hits, server) = serve_statuses(listener, vec![(status, None, body); 8]).await;
    let server = AbortOnDropHandle::new(server);

    let gcx = crate::global_context::tests::make_test_gcx().await;
    let app = AppState::from_gcx(gcx.clone()).await;
    let mut session = crate::chat::types::ChatSession::new("subchat-retry-test".into());
    session.thread.recovery_policy = Some(refact_core::recovery::RecoveryPolicyOverrides {
        delay_ms: Some(0),
        ..Default::default()
    });
    app.chat.sessions.write().await.insert(
        session.chat_id.clone(),
        Arc::new(tokio::sync::Mutex::new(session)),
    );
    *gcx.privacy_policy_load.write().unwrap() = PolicyLoad::default();
    let model_id = "test/subchat-retry";
    let model = Arc::new(ChatModelRecord {
        base: BaseModelRecord {
            id: model_id.to_string(),
            name: "subchat-retry".to_string(),
            endpoint: format!("http://{address}/v1/chat/completions"),
            wire_format: WireFormat::OpenaiChatCompletions,
            tokenizer: "fake".to_string(),
            n_ctx: 8192,
            ..Default::default()
        },
        supports_tools: false,
        supports_temperature: false,
        ..Default::default()
    });
    let mut caps = CodeAssistantCaps::default();
    caps.chat_models = IndexMap::new();
    caps.chat_models.insert(model_id.to_string(), model);
    caps.defaults.chat_default_model = model_id.to_string();
    {
        crate::global_context::tests::install_stamped_caps(
            &app.gcx,
            Arc::new(caps),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .await;
    }

    let messages = vec![ChatMessage::new("user".to_string(), "hello".to_string())];
    let ccx = Arc::new(tokio::sync::Mutex::new(
        crate::at_commands::at_commands::AtCommandsContext::new_from_app(
            app,
            8192,
            1,
            false,
            messages.clone(),
            "subchat-retry-test".to_string(),
            None,
            model_id.to_string(),
            None,
            None,
        )
        .await,
    ));
    let send = crate::subchat::subchat_stream(
        ccx,
        model_id,
        "agent",
        messages,
        vec![],
        false,
        None,
        512,
        Option::<ReasoningEffort>::None,
        CacheControl::Ephemeral,
        false,
        None,
        true,
    );
    let result = tokio::time::timeout(Duration::from_secs(10), send).await;
    server.abort();
    if let Err(error) = server.await {
        assert!(error.is_cancelled(), "loopback provider failed: {error}");
    }
    let error = result.expect("subchat must terminate").unwrap_err();
    let count = hits.load(Ordering::SeqCst);
    (count, error)
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn subchat_401_is_sent_once() {
    let (count, error) = run_subchat(401).await;

    assert_eq!(count, 1, "{error}");
    assert!(error.contains("401"), "{error}");
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn subchat_persistent_503_stops_at_shared_retry_budget() {
    let (count, error) = run_subchat(503).await;

    assert_eq!(count, 3, "{error}");
    assert!(error.contains("503"), "{error}");
}
