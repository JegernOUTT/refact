use super::versioned_settings_tests::{http_fixture, read_request, scoped_http_model};
use super::*;
use futures::FutureExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

#[derive(Clone, Copy)]
enum NativeEnd {
    Eof,
    DroppedBody,
    MalformedJson,
    InvalidUtf8,
    BadCrc,
}

impl NativeEnd {
    fn is_corrupt(self) -> bool {
        matches!(self, Self::MalformedJson | Self::InvalidUtf8 | Self::BadCrc)
    }
}

#[derive(Clone, Copy)]
enum Script {
    Unavailable,
    DropBeforeHeaders,
    DropAfterDelta,
    Native {
        bedrock: bool,
        visible: bool,
        end: NativeEnd,
    },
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
    let provider = "retry-boundary";
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (app, params, scope, mut admitted) = if let Script::Native {
        bedrock, ..
    } = script
    {
        let mut model = tests::model_record(provider);
        if bedrock {
            use refact_core::claude_backend::{
                ClaudeBackend, ClaudeTransportConfig, CLAUDE_TRANSPORT_HEADER,
            };
            model.wire_format = WireFormat::AnthropicMessages;
            model.endpoint = format!("{base}/v1/messages");
            model.extra_headers.insert(
                CLAUDE_TRANSPORT_HEADER.into(),
                serde_json::to_string(&ClaudeTransportConfig {
                    backend: ClaudeBackend::Bedrock,
                    base_url: Some(base),
                    aws_region: Some("us-east-1".into()),
                    auth_token: Some("fixture-native-token".into()),
                    ..Default::default()
                })
                .unwrap(),
            );
        } else {
            model.wire_format = WireFormat::OllamaNative;
            model.endpoint = format!("{base}/api/chat");
        }
        scoped_http_model(model, false).await
    } else {
        http_fixture(&listener, provider, false).await
    };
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
        let path = match script {
            Script::Native { bedrock: true, .. } => "/model/model/invoke-with-response-stream",
            Script::Native { bedrock: false, .. } => "/api/chat",
            _ => "/v1/responses",
        };
        assert!(request.starts_with(&format!("POST {path} HTTP/1.1\r\n")));
        assert!(request.contains("hello"));
        assert_eq!(admitted.try_recv(), Ok(()));
        match script {
            Script::Native { bedrock, visible, end } => {
                let (content_type, mut body) = if bedrock {
                    ("application/vnd.amazon.eventstream", super::claude_cloud_tests::frame(if visible {
                        r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"visible"}}"#
                    } else {
                        r#"{"type":"ping"}"#
                    }))
                } else {
                    ("application/x-ndjson", if visible {
                        b"{\"message\":{\"content\":\"visible\"},\"done\":false}\n".to_vec()
                    } else {
                        b"{\"done\":false}\n".to_vec()
                    })
                };
                // A closed connection is either a truncated HTTP body or a clean wire EOF
                // without the native completion signal. Neither is a provider rejection.
                match end {
                    NativeEnd::MalformedJson => body.extend_from_slice(b"not-json\n"),
                    NativeEnd::InvalidUtf8 => body.extend_from_slice(b"\xff\n"),
                    NativeEnd::BadCrc => {
                        let mut frame = super::claude_cloud_tests::frame(r#"{"type":"ping"}"#);
                        *frame.last_mut().unwrap() ^= 1;
                        body.extend(frame);
                    }
                    NativeEnd::Eof | NativeEnd::DroppedBody => {}
                }
                let length = if matches!(end, NativeEnd::DroppedBody) { "Content-Length: 4096\r\n" } else { "" };
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\n{length}Connection: close\r\n\r\n").as_bytes()).await.unwrap();
                socket.write_all(&body).await.unwrap();
            }
            Script::Unavailable => {
                socket.write_all(b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
            }
            Script::DropBeforeHeaders => {}
            Script::DropAfterDelta => {
                socket.write_all(concat!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 4096\r\n\r\n",
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"visible\"}\n\n",
                ).as_bytes()).await.unwrap();
            }
        }
        let wait_for_delta = match script {
            Script::Native { visible, end, .. } => visible && !end.is_corrupt(),
            Script::DropAfterDelta => true,
            _ => false,
        };
        if wait_for_delta {
            tokio::select! {
                result = &mut stream => panic!("stream returned before visible output: {:?}", result.err()),
                output = observed => output.unwrap(),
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
    // The cloud adapter uses a separate client send path. The listener above counts
    // physical POSTs on both paths; the generic client's execute count is extra evidence.
    if !matches!(
        script,
        Script::Native {
            bedrock: true,
            ..
        }
    ) {
        assert_eq!(executions.load(Ordering::SeqCst), 1);
    }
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

async fn assert_native_loss(bedrock: bool) {
    for visible in [false, true] {
        for drop_body in [false, true] {
            let (error, text) = run_http_script(Script::Native {
                bedrock,
                visible,
                end: if drop_body {
                    NativeEnd::DroppedBody
                } else {
                    NativeEnd::Eof
                },
            })
            .await;
            assert_eq!(text, if visible { "visible" } else { "" });
            assert_eq!(error.partial_output_emitted, visible);
            assert!(!error.permits_automatic_retry());
            assert!(!error.should_retry(0, &AtomicBool::new(false)));
            if !visible {
                assert_eq!(error.message, DELIVERY_UNKNOWN);
            } else if drop_body {
                assert!(error.message.starts_with("Stream error:"), "{error}");
                assert!(!error.message.contains("fixture-native-token"));
            } else {
                assert_eq!(
                    error.message,
                    "LLM stream ended unexpectedly without completion signal"
                );
            }
        }
    }
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn scoped_native_ollama_loss_keeps_output_and_does_not_resend() {
    assert_native_loss(false).await;
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn scoped_native_bedrock_loss_keeps_output_and_does_not_resend() {
    assert_native_loss(true).await;
}

async fn assert_native_framing_error(end: NativeEnd, cause: &str) {
    let bedrock = matches!(end, NativeEnd::BadCrc);
    for visible in [true, false] {
        // Coalesce the prefix (either a no-op or a visible delta) and the corrupt record.
        let (error, text) = run_http_script(Script::Native {
            bedrock,
            visible,
            end,
        })
        .await;
        assert_eq!(text, if visible { "visible" } else { "" });
        assert_eq!(error.partial_output_emitted, visible);
        if visible {
            assert_eq!(error.message, cause);
        } else {
            assert_eq!(error.message, DELIVERY_UNKNOWN);
        }
        assert!(!error.permits_automatic_retry());
        assert!(!error.should_retry(0, &AtomicBool::new(false)));
    }
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn scoped_native_framing_loss_malformed_ollama_json() {
    assert_native_framing_error(
        NativeEnd::MalformedJson,
        "Malformed stream chunk: json parse: expected ident at line 1 column 2",
    )
    .await;
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn scoped_native_framing_loss_invalid_ollama_utf8() {
    assert_native_framing_error(
        NativeEnd::InvalidUtf8,
        "Malformed stream chunk: utf8: invalid utf-8 sequence of 1 bytes from index 0",
    )
    .await;
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn scoped_native_framing_loss_bad_bedrock_message_crc() {
    assert_native_framing_error(NativeEnd::BadCrc, "Bedrock message CRC mismatch").await;
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn disconnected_websocket_after_visible_output_is_not_retry_eligible_and_does_not_resend() {
    let error = tests::assert_codex_websocket_partial_failure(None, true).await;
    assert_eq!(error.message, DELIVERY_UNKNOWN);
    assert!(!error.permits_automatic_retry());
    assert!(!error.should_retry(0, &AtomicBool::new(false)));
}
