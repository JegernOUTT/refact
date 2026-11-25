use super::versioned_settings_tests::{http_fixture, read_request};
use super::*;
use futures::FutureExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

#[derive(Clone, Copy)]
enum Script {
    Unavailable,
    DropBeforeHeaders,
    DropAfterDelta,
}

struct ObservedOutput {
    text: String,
    first_delta: Option<oneshot::Sender<()>>,
}

impl StreamCollector for ObservedOutput {
    fn on_delta_ops(&mut self, _: usize, ops: Vec<DeltaOp>) {
        for op in ops {
            if let DeltaOp::AppendContent {
                text,
            } = op
            {
                self.text.push_str(&text);
                if !text.is_empty() {
                    if let Some(first_delta) = self.first_delta.take() {
                        first_delta.send(()).unwrap();
                    }
                }
            }
        }
    }

    fn on_usage(&mut self, _: &ChatUsage) {}

    fn on_finish(&mut self, _: usize, _: Option<String>) {}
}

async fn run_http_script(script: Script) -> (LlmStreamError, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (app, params, scope, mut admitted) = http_fixture(&listener, "retry-boundary", false).await;
    let (first_delta, observed) = oneshot::channel();
    let mut collector = ObservedOutput {
        text: String::new(),
        first_delta: Some(first_delta),
    };
    let executions = Arc::new(AtomicU64::new(0));
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        let stream = CONNECT_EXECUTIONS.scope(
            executions.clone(),
            with_provider_scope(Some(scope), run_llm_stream(app, params, &mut collector)),
        );
        tokio::pin!(stream);
        let (mut socket, request) = tokio::select! {
            result = &mut stream => panic!("stream returned before the POST: {:?}", result.err()),
            request = read_request(&listener) => request,
        };
        assert!(request.starts_with("POST /v1/responses HTTP/1.1\r\n"));
        assert!(request.contains("hello"));
        assert_eq!(admitted.try_recv(), Ok(()));
        match script {
            Script::Unavailable => {
                socket.write_all(b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
            }
            Script::DropBeforeHeaders => {}
            Script::DropAfterDelta => {
                socket.write_all(concat!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 4096\r\n\r\n",
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"visible\"}\n\n",
                ).as_bytes()).await.unwrap();
                tokio::select! {
                    result = &mut stream => panic!("stream returned before visible output: {:?}", result.err()),
                    output = observed => output.unwrap(),
                }
            }
        }
        drop(socket);
        tokio::select! {
            biased;
            _ = listener.accept() => panic!("one stream attempt must not send a second POST"),
            result = &mut stream => result,
        }
    })
    .await
    .expect("loopback stream attempt must finish");
    assert_eq!(executions.load(Ordering::SeqCst), 1);
    assert!(listener.accept().now_or_never().is_none());
    (result.err().expect("script must fail"), collector.text)
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn explicit_http_503_is_retry_eligible_without_a_silent_resend() {
    let (error, output) = run_http_script(Script::Unavailable).await;
    assert!(error.message.starts_with("LLM error (503"), "{error}");
    assert_eq!(error.retry_after_ms(), 2_000);
    assert!(output.is_empty());
    assert!(!error.partial_output_emitted);
    assert!(error.should_retry(0, &AtomicBool::new(false)), "{error}");
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn ambiguous_http_delivery_is_not_retry_eligible_and_does_not_resend() {
    let (error, output) = run_http_script(Script::DropBeforeHeaders).await;
    assert_eq!(error.message, DELIVERY_UNKNOWN);
    assert!(output.is_empty());
    assert!(!error.partial_output_emitted);
    assert!(!error.permits_automatic_retry());
    assert!(!error.should_retry(0, &AtomicBool::new(false)));
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn truncated_sse_after_visible_output_is_not_retry_eligible_and_does_not_resend() {
    let (error, output) = run_http_script(Script::DropAfterDelta).await;
    assert!(error.message.starts_with("Stream error:"), "{error}");
    assert_eq!(output, "visible");
    assert!(error.partial_output_emitted);
    assert!(!error.permits_automatic_retry());
    assert!(!error.should_retry(0, &AtomicBool::new(false)));
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn disconnected_websocket_after_visible_output_is_not_retry_eligible_and_does_not_resend() {
    let error = tests::assert_codex_websocket_partial_failure(None, true).await;
    assert!(error.message.contains("WebSocket stream error"), "{error}");
    assert!(error.retry_decision().is_retryable_transient(), "{error}");
    assert!(!error.permits_automatic_retry());
    assert!(!error.should_retry(0, &AtomicBool::new(false)));
}
