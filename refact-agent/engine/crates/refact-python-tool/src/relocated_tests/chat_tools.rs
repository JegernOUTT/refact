//! `chat::tools` tests that run real Python, relocated from `refact-lsp`.
use std::sync::Arc;

use tokio::sync::Notify;

use crate::call_validation::ChatMessage;
use crate::chat::tools::{process_tool_calls_once, ToolStepOutcome, BEFORE_TOOL_RESULTS_MERGE};

#[tokio::test]
async fn preempt_at_inline_python_merge_keeps_the_closed_call_closed() {
    use crate::tools::tool_python::tests::{call, fixture, with_tools};
    use refact_chat_api::{DeliveryOutcome, PendingDelivery, PushMode};
    use std::time::Duration;
    use tokio_util::task::AbortOnDropHandle;

    const CHAT: &str = "python-test";
    const OLD: &str = "inline-python";
    let (_dir, app, _) = fixture().await;
    let app = with_tools(app);
    let session = app.chat.sessions.read().await[CHAT].clone();
    {
        let mut locked = session.lock().await;
        locked.thread.model = "model".into();
        locked.add_message(ChatMessage {
            role: "assistant".into(),
            tool_calls: Some(vec![call(OLD, "42", false)]),
            ..Default::default()
        });
    }
    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let execution = AbortOnDropHandle::new(tokio::spawn(BEFORE_TOOL_RESULTS_MERGE.scope(
        (entered.clone(), release.clone()),
        {
            let app = app.clone();
            let session = session.clone();
            async move { process_tool_calls_once(app, session, "agent", Some("model")).await }
        },
    )));
    tokio::time::timeout(Duration::from_secs(10), entered.notified())
        .await
        .expect("the inline result did not reach the merge boundary");
    let jobs = app.runtime.tool_jobs.list(Some(CHAT));
    let [(job, true)] = jobs.as_slice() else {
        panic!("the real Python invocation must be terminal and inspectable before preempt");
    };
    assert_eq!(job.status, crate::tool_jobs::JobStatus::Succeeded);
    let preempted_messages = {
        let mut locked = session.lock().await;
        let prefix_len = locked.messages.len();
        let original_messages = serde_json::to_value(&locked.messages).unwrap();
        assert!(locked
            .messages
            .iter()
            .any(|message| message.role == "assistant"
                && message
                    .tool_calls
                    .iter()
                    .flatten()
                    .any(|call| call.id == OLD)));
        assert_eq!(
            locked
                .enqueue_delivery(PendingDelivery::new(
                    vec![ChatMessage::new("user".into(), "urgent".into())],
                    PushMode::Preempt,
                    "engine.chats.send",
                    true,
                ))
                .unwrap(),
            DeliveryOutcome::Delivered,
        );
        assert_eq!(
            serde_json::to_value(&locked.messages[..prefix_len]).unwrap(),
            original_messages,
            "preempt changed the original assistant call"
        );
        let results: Vec<_> = locked
            .messages
            .iter()
            .filter(|message| message.tool_call_id == OLD)
            .collect();
        let [result] = results.as_slice() else {
            panic!("expected one cancellation result before releasing the late Python result");
        };
        assert_eq!(result.role, "tool");
        assert_eq!(result.tool_failed, Some(true));
        assert_eq!(
            result.content.content_text_only(),
            "Tool call cancelled by interruption."
        );
        assert!(!locked.has_pending_tool_result_window());
        serde_json::to_value(&locked.messages).unwrap()
    };
    release.notify_one();
    let outcome = tokio::time::timeout(Duration::from_secs(10), execution)
        .await
        .unwrap()
        .unwrap();
    let locked = session.lock().await;
    assert_eq!(
        serde_json::to_value(&locked.messages).unwrap(),
        preempted_messages,
        "the late Python result changed the closed transcript"
    );
    assert!(matches!(outcome, ToolStepOutcome::Stop));
    drop(locked);
    assert!(app.runtime.tool_jobs.background_terminal_refs().is_empty());
    app.runtime.tool_jobs.shutdown().await;
    app.python_tool.registry.shutdown_all().await;
}
