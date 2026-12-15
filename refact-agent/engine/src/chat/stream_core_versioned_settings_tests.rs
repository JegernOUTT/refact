use super::*;
use crate::chat::handlers::instant_settings::{ProviderScope, SettingsPin, SETTINGS_DISPATCH_REFUSED};
use crate::chat::types::ExternalReloadPending;
use crate::providers::{custom::CustomProvider, instance::ProviderInstance};
use futures::FutureExt;
use refact_chat_api::TrajectorySourceIdentity;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, Mutex};

const DEADLINE: Duration = Duration::from_secs(5);
const CHAT_ID: &str = "versioned-transport";
const REQUEST_ID: &str = "versioned-send";
const STATIC_BEARER: &str = "fixture-static-key";
const COMMAND_BEARER: &str = "fixture-command-key";
const SSE: &str = "Content-Type: text/event-stream\r\n";
const COMPLETED: &str = "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"completed\",\"status\":\"completed\",\"output\":[]}}\n\n";

async fn scoped_chat(
    app: &AppState,
    params: &mut StreamRunParams,
) -> (ProviderScope, oneshot::Receiver<()>) {
    let mut session = ChatSession::new(CHAT_ID.into());
    session.thread.model = params.model_rec.id.clone();
    session.messages = params.llm_request.messages.clone();
    params.chat_id = Some(CHAT_ID.into());
    params.abort_flag = Some(session.abort_flag.clone());
    params.abort_token = Some(session.execution_cancellation.clone());
    let caps = Arc::new(crate::caps::CodeAssistantCaps::default());
    crate::global_context::tests::install_stamped_caps(
        &app.gcx,
        caps.clone(),
        std::time::UNIX_EPOCH.elapsed().unwrap().as_secs(),
    )
    .await;
    let pin = SettingsPin {
        revision: session.settings_revision(),
        request_id: REQUEST_ID.into(),
        compression_cap: session.compression_cap_fence(),
        caps: Some(caps),
        caps_error: None,
        model_id: session.thread.model.clone(),
        draft_receipt: None,
        committed_modes: None,
    };
    session.attach_settings_dispatch(Some(pin.clone()));
    let execution_abort = session.execution_abort.clone();
    let execution_cancellation = session.execution_cancellation.clone();
    let session = Arc::new(Mutex::new(session));
    app.chat
        .sessions
        .write()
        .await
        .insert(CHAT_ID.into(), session.clone());
    let (start, count) = oneshot::channel();
    let scope = ProviderScope {
        app: app.clone(),
        session,
        pin,
        execution_abort,
        execution_cancellation,
        main_request: true,
        admitted: Arc::new(AtomicBool::new(false)),
        count_start: Some(Arc::new(std::sync::Mutex::new(Some(start)))),
    };
    (scope, count)
}

async fn install_endpoint(app: &AppState, model: &BaseModelRecord, endpoint: String) -> u64 {
    let (provider, _) = model.id.split_once('/').unwrap();
    let mut registry = app.model.providers.write().await;
    registry.add(Box::new(ProviderInstance::from_inner(
        provider,
        Box::new(CustomProvider {
            chat_endpoint: endpoint,
            api_key: model.api_key.clone(),
            credential: model.credential.clone(),
            extra_headers: model.extra_headers.clone(),
            wire_format: Some(model.wire_format),
            enabled: true,
            enabled_models: vec![model.name.clone()],
            ..Default::default()
        }),
    )));
    registry.instance_revisions()[provider]
}

pub(super) fn guarded_context_file() -> crate::call_validation::ChatMessage {
    use crate::call_validation::{ChatContent, ChatMessage, ContextFile};

    ChatMessage {
        role: "context_file".into(),
        content: ChatContent::ContextFiles(vec![ContextFile {
            file_name: ".env".into(),
            file_content: "guarded".into(),
            line1: 1,
            line2: 1,
            ..Default::default()
        }]),
        ..Default::default()
    }
}

pub(super) async fn http_fixture(
    listener: &TcpListener,
    provider: &str,
    restricted: bool,
) -> (
    AppState,
    StreamRunParams,
    ProviderScope,
    oneshot::Receiver<()>,
) {
    let mut model = tests::model_record(provider);
    model.endpoint = format!("http://{}/v1/responses", listener.local_addr().unwrap());
    model.wire_format = WireFormat::OpenaiResponses;
    model.api_key = STATIC_BEARER.into();
    scoped_http_model(model, restricted).await
}

pub(super) async fn scoped_http_model(
    model: BaseModelRecord,
    restricted: bool,
) -> (
    AppState,
    StreamRunParams,
    ProviderScope,
    oneshot::Receiver<()>,
) {
    let (provider, _) = model.id.split_once('/').unwrap();
    let app = tests::app_with_privacy_policy(tests::privacy_policy(provider)).await;
    install_endpoint(&app, &model, model.endpoint.clone()).await;
    let mut params = tests::controlled_params(&model, None, None);
    if restricted {
        params
            .llm_request
            .messages
            .insert(0, guarded_context_file());
    }
    params.llm_request.stream = true;
    let (scope, count) = scoped_chat(&app, &mut params).await;
    (app, params, scope, count)
}

pub(super) async fn read_request(listener: &TcpListener) -> (TcpStream, String) {
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut request = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        let len = socket.read(&mut chunk).await.unwrap();
        assert_ne!(len, 0, "socket closed before a complete HTTP request");
        request.extend_from_slice(&chunk[..len]);
        if let Some(offset) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
            let end = offset + 4;
            let length = String::from_utf8_lossy(&request[..end])
                .to_ascii_lowercase()
                .lines()
                .find_map(|line| {
                    line.strip_prefix("content-length:")
                        .map(|value| value.trim().parse::<usize>().unwrap())
                })
                .unwrap();
            if request.len() >= end + length {
                return (socket, String::from_utf8(request).unwrap());
            }
        }
        assert!(request.len() < 64 * 1024);
    }
}

async fn reply(socket: &mut TcpStream, status: &str, headers: &str, body: &str) {
    socket.write_all(format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len(),
    ).as_bytes()).await.unwrap();
}

fn assert_not_dispatched(
    scope: &ProviderScope,
    count: &mut oneshot::Receiver<()>,
    listener: &TcpListener,
) {
    assert!(!scope.admitted.load(Ordering::Acquire));
    assert_eq!(count.try_recv(), Err(oneshot::error::TryRecvError::Empty));
    assert!(
        listener.accept().now_or_never().is_none(),
        "unexpected loopback request"
    );
}

#[derive(Clone, Copy, Debug)]
enum AuthorityChange {
    ReplacedSession,
    ExternalReload,
    ClosedSession,
    CompressionValue,
    CompressionPending,
    PrivacyIdentity,
    PrivacyEpoch,
    AllowedDestinationRemoved,
    ProviderEndpoint,
}

impl AuthorityChange {
    async fn apply(
        self,
        app: &AppState,
        scope: &ProviderScope,
        model: &BaseModelRecord,
        new_endpoint: &TcpListener,
    ) {
        match self {
            Self::ReplacedSession => {
                let old = app
                    .chat
                    .sessions
                    .write()
                    .await
                    .insert(
                        CHAT_ID.into(),
                        Arc::new(Mutex::new(ChatSession::new(CHAT_ID.into()))),
                    )
                    .unwrap();
                assert!(Arc::ptr_eq(&old, &scope.session));
            }
            Self::ExternalReload => {
                scope.session.lock().await.external_reload_pending = Some(
                    ExternalReloadPending::update(TrajectorySourceIdentity::Normal),
                );
            }
            Self::ClosedSession => scope.session.lock().await.close_event_channel(),
            Self::CompressionValue => {
                scope.session.lock().await.thread.auto_compression_cap = Some(8192)
            }
            Self::CompressionPending => {
                scope
                    .session
                    .lock()
                    .await
                    .thread
                    .auto_compression_cap_pending = false
            }
            Self::PrivacyIdentity => {
                let mut load = app.gcx.privacy_policy_load.write().unwrap();
                load.policy = Arc::new((*load.policy).clone());
                drop(load);
                crate::privacy::publish_test_filename_inputs(&app.gcx);
            }
            Self::PrivacyEpoch => crate::privacy::classification_cache::invalidate(&app.gcx),
            Self::AllowedDestinationRemoved => {
                app.gcx.privacy_policy_load.write().unwrap().policy =
                    Arc::new(tests::privacy_policy("different-destination"));
                crate::privacy::publish_test_filename_inputs(&app.gcx);
                crate::privacy::classification_cache::invalidate(&app.gcx);
            }
            Self::ProviderEndpoint => {
                let (provider, _) = model.id.split_once('/').unwrap();
                let original = app.model.providers.read().await.instance_revisions()[provider];
                let replacement = install_endpoint(
                    app,
                    model,
                    format!("http://{}/v1/responses", new_endpoint.local_addr().unwrap()),
                )
                .await;
                assert_ne!(replacement, original);
            }
        }
    }
}

async fn assert_http_refuses_at_handoff(change: AuthorityChange) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let alternate = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (app, params, scope, mut count) = http_fixture(&listener, "versioned-http", true).await;
    let mut prepared = with_provider_scope(
        Some(scope.clone()),
        prepare_llm_stream_request(&app, &params, None, None),
    )
    .await
    .unwrap()
    .unwrap();
    let progress_session = Arc::new(Mutex::new(ChatSession::new("progress".into())));
    let progress = StreamProgress::new(&progress_session, 1, "draft".into());
    let parked = progress_session.lock().await;
    let send = with_provider_scope(
        Some(scope.clone()),
        send_http_stream_request_with_progress(&app, &params, &mut prepared, Some(&progress)),
    );
    tokio::pin!(send);
    assert!(futures::poll!(&mut send).is_pending(), "{change:?}");
    assert_not_dispatched(&scope, &mut count, &listener);
    change
        .apply(&app, &scope, &params.model_rec, &alternate)
        .await;
    let _provider_writer = if matches!(change, AuthorityChange::ProviderEndpoint) {
        Some(app.model.providers.write().await)
    } else {
        None
    };
    drop(parked);
    let error = tokio::time::timeout(DEADLINE, async {
        tokio::select! {
            biased;
            _ = listener.accept() => panic!("{change:?} reached the original endpoint"),
            _ = alternate.accept() => panic!("{change:?} reached the replacement endpoint"),
            result = send => result.err().expect("stale handoff must fail"),
        }
    })
    .await
    .unwrap();
    match change {
        AuthorityChange::ClosedSession => assert_eq!(error.message, ABORT_ERROR_MESSAGE),
        _ => assert_eq!(error.message, SETTINGS_DISPATCH_REFUSED, "{change:?}"),
    }
    assert_not_dispatched(&scope, &mut count, &listener);
    assert!(alternate.accept().now_or_never().is_none());
}

#[tokio::test]
async fn http_transport_refuses_a_displaced_incarnation_after_preparation() {
    assert_http_refuses_at_handoff(AuthorityChange::ReplacedSession).await;
}

#[tokio::test]
async fn http_transport_refuses_external_reload_and_closed_session_at_handoff() {
    assert_http_refuses_at_handoff(AuthorityChange::ExternalReload).await;
    assert_http_refuses_at_handoff(AuthorityChange::ClosedSession).await;
}

#[tokio::test]
async fn http_transport_refuses_changed_cap_value_or_pending_at_handoff() {
    for change in [
        AuthorityChange::CompressionValue,
        AuthorityChange::CompressionPending,
    ] {
        assert_http_refuses_at_handoff(change).await;
    }
}

#[tokio::test]
async fn http_transport_distinguishes_privacy_rule_changes_from_cache_churn() {
    for change in [
        AuthorityChange::PrivacyIdentity,
        AuthorityChange::PrivacyEpoch,
        AuthorityChange::AllowedDestinationRemoved,
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (app, params, scope, mut count) = http_fixture(&listener, "versioned-http", true).await;
        let mut prepared = with_provider_scope(
            Some(scope.clone()),
            prepare_llm_stream_request(&app, &params, None, None),
        )
        .await
        .unwrap()
        .unwrap();
        change
            .apply(&app, &scope, &params.model_rec, &listener)
            .await;
        let send = with_provider_scope(
            Some(scope.clone()),
            send_http_stream_request_with_progress(&app, &params, &mut prepared, None),
        );
        if matches!(change, AuthorityChange::AllowedDestinationRemoved) {
            let error = tokio::time::timeout(DEADLINE, async {
                tokio::select! {
                    biased;
                    _ = listener.accept() => panic!("tightened filename rules allowed provider I/O"),
                    result = send => result.err().expect("filename policy must refuse the send"),
                }
            }).await.unwrap();
            assert!(
                error
                    .message
                    .starts_with("Filename privacy rules do not allow"),
                "{error}"
            );
            assert_not_dispatched(&scope, &mut count, &listener);
            continue;
        }
        let (result, ()) = tokio::time::timeout(DEADLINE, async {
            tokio::join!(send, async {
                let (mut socket, request) = read_request(&listener).await;
                assert!(request.contains("guarded"));
                assert_eq!(count.try_recv(), Ok(()));
                reply(&mut socket, "200 OK", SSE, COMPLETED).await;
            })
        })
        .await
        .unwrap();
        assert!(result.is_ok(), "{change:?}");
        assert!(scope.admitted.load(Ordering::Acquire));
    }
}

#[tokio::test]
async fn http_transport_rechecks_flattened_context_paths_after_preparation() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (app, mut params, scope, mut count) =
        http_fixture(&listener, "versioned-http", false).await;
    params.llm_request.messages[0].content =
        crate::call_validation::ChatContent::SimpleText("flattened context".into());
    let mut prepared = FLATTENED_CONTEXT_PATHS
        .scope(
            Arc::from(vec![std::path::PathBuf::from(".env")]),
            with_provider_scope(
                Some(scope.clone()),
                prepare_llm_stream_request(&app, &params, None, None),
            ),
        )
        .await
        .unwrap()
        .unwrap();
    AuthorityChange::AllowedDestinationRemoved
        .apply(&app, &scope, &params.model_rec, &listener)
        .await;
    let send = with_provider_scope(
        Some(scope.clone()),
        send_http_stream_request_with_progress(&app, &params, &mut prepared, None),
    );
    let error = tokio::select! {
        biased;
        _ = listener.accept() => panic!("tightened filename rules allowed analyzer provider I/O"),
        result = send => result.err().expect("filename policy must refuse the analyzer send"),
    };
    assert!(
        error
            .message
            .starts_with("Filename privacy rules do not allow"),
        "{error}"
    );
    assert_not_dispatched(&scope, &mut count, &listener);
}

#[tokio::test]
async fn http_transport_refuses_repointed_provider_instance_after_preparation() {
    assert_http_refuses_at_handoff(AuthorityChange::ProviderEndpoint).await;
}

#[tokio::test]
async fn queued_cap_resolution_keeps_its_turn_ahead_of_later_readers() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (_, params, scope, _) = http_fixture(&listener, "pending-cap", false).await;
    let held = scope.session.lock().await;
    assert!(held.thread.auto_compression_cap_pending);
    tokio::time::pause();
    let boundary = scope.lock_for_boundary(false, false);
    tokio::pin!(boundary);
    assert!(futures::poll!(&mut boundary).is_pending());
    let reader = scope.session.lock();
    tokio::pin!(reader);
    assert!(futures::poll!(&mut reader).is_pending());
    drop(held);

    let mut live = tokio::time::timeout(DEADLINE, boundary)
        .await
        .unwrap()
        .expect("the queued send must not surrender its session guard to the next reader");
    assert!(scope
        .resolve_compression_cap_locked(&scope.session, &mut live, &params.model_rec.id, 100_000)
        .unwrap());
    drop(live);
    let observed = tokio::time::timeout(DEADLINE, reader).await.unwrap();
    assert_eq!(observed.thread.auto_compression_cap, Some(60_000));
    assert!(!observed.thread.auto_compression_cap_pending);
}

#[tokio::test]
async fn queued_admission_rechecks_authority_and_honors_stop_and_deadline() {
    use crate::chat::handlers::instant_settings::admit_provider_request_checked;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (_, _, scope, mut count) = http_fixture(&listener, "pending-admission", false).await;
    tokio::time::pause();
    let pending = || {
        with_provider_scope(
            Some(scope.clone()),
            admit_provider_request_checked(false, || panic!("stale send reached admission")),
        )
    };
    let mut held = scope.session.lock().await;
    let stale = pending();
    tokio::pin!(stale);
    assert!(futures::poll!(&mut stale).is_pending());
    assert!(held.thread.auto_compression_cap_pending);
    held.thread.auto_compression_cap_pending = false;
    drop(held);
    let error = stale
        .now_or_never()
        .expect("the changed cap must be rejected on acquisition")
        .unwrap_err();
    assert_eq!(error.message, SETTINGS_DISPATCH_REFUSED);
    assert_not_dispatched(&scope, &mut count, &listener);

    let mut held = scope.session.lock().await;
    held.thread.auto_compression_cap_pending = true;
    let blocked = pending();
    tokio::pin!(blocked);
    assert!(futures::poll!(&mut blocked).is_pending());
    tokio::time::advance(Duration::from_millis(249)).await;
    assert!(futures::poll!(&mut blocked).is_pending());
    let error = tokio::time::timeout(Duration::from_millis(1), blocked)
        .await
        .expect("session wait exceeded its deadline")
        .unwrap_err();
    assert_eq!(error.message, SETTINGS_DISPATCH_REFUSED);
    let stopped = pending();
    tokio::pin!(stopped);
    assert!(futures::poll!(&mut stopped).is_pending());
    held.cancel_execution();
    assert_eq!(
        stopped.now_or_never().unwrap().unwrap_err().message,
        ABORT_ERROR_MESSAGE
    );
    assert_not_dispatched(&scope, &mut count, &listener);
}

#[tokio::test]
async fn prepared_http_transport_admits_while_provider_registry_writer_is_held() {
    let (listener, app, params, scope, mut count, _, mut prepared) =
        prepared_draft_http_fixture().await;
    let _writer = app.model.providers.write().await;
    let send = with_provider_scope(
        Some(scope.clone()),
        send_http_stream_request_with_progress(&app, &params, &mut prepared, None),
    );
    let (result, ()) = tokio::time::timeout(DEADLINE, async {
        tokio::join!(send, async {
            let (mut socket, request) = read_request(&listener).await;
            assert!(request.starts_with("POST /v1/responses "));
            assert_eq!(count.try_recv(), Ok(()));
            reply(&mut socket, "200 OK", SSE, COMPLETED).await;
        })
    })
    .await
    .unwrap();
    assert!(result.is_ok());
    assert!(scope.admitted.load(Ordering::Acquire));
}

async fn prepared_draft_http_fixture() -> (
    TcpListener,
    AppState,
    StreamRunParams,
    ProviderScope,
    oneshot::Receiver<()>,
    crate::caps::CodeAssistantCaps,
    PreparedLlmStreamRequest,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (app, mut params, mut scope, count) =
        http_fixture(&listener, "versioned-http", false).await;
    params.llm_request.params.max_tokens = 4096;
    let mut caps = crate::caps::CodeAssistantCaps::default();
    let model = &params.model_rec;
    caps.chat_models.insert(
        model.id.clone(),
        Arc::new(crate::caps::ChatModelRecord {
            base: BaseModelRecord {
                enabled: true,
                ..model.clone()
            },
            max_output_tokens: Some(4096),
            ..Default::default()
        }),
    );
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
    crate::global_context::tests::install_stamped_caps(&app.gcx, Arc::new(caps.clone()), now).await;
    let draft_id = uuid::Uuid::new_v4().to_string();
    let draft = crate::chat::draft_settings::resolve(
        &app,
        &draft_id,
        refact_chat_api::ResolveDraftSettingsRequest {
            client_request_id: "preview".into(),
            model: Some(model.id.clone()),
            mode: None,
            draft_settings_token: None,
            patch: None,
        },
    )
    .await
    .unwrap();
    scope.pin.draft_receipt = Some(
        app.gcx
            .draft_settings
            .get(&draft_id, draft["draft_settings_token"].as_str().unwrap())
            .unwrap(),
    );
    let prepared = with_provider_scope(
        Some(scope.clone()),
        prepare_llm_stream_request(&app, &params, None, None),
    )
    .await
    .unwrap()
    .unwrap();
    (listener, app, params, scope, count, caps, prepared)
}

#[tokio::test]
async fn draft_http_transport_admits_while_caps_state_writer_is_held() {
    let (listener, app, params, scope, mut count, _, mut prepared) =
        prepared_draft_http_fixture().await;
    let _writer = app.gcx.caps_state.write().await;
    let send = with_provider_scope(
        Some(scope.clone()),
        send_http_stream_request_with_progress(&app, &params, &mut prepared, None),
    );
    let (result, ()) = tokio::time::timeout(DEADLINE, async {
        tokio::join!(send, async {
            let (mut socket, request) = read_request(&listener).await;
            assert!(request.starts_with("POST /v1/responses "));
            assert_eq!(count.try_recv(), Ok(()));
            reply(&mut socket, "200 OK", SSE, COMPLETED).await;
        })
    })
    .await
    .unwrap();
    assert!(result.is_ok());
    assert!(scope.admitted.load(Ordering::Acquire));
}

#[tokio::test]
async fn draft_http_transport_keeps_prepared_limits_after_caps_republication() {
    let (listener, app, params, scope, mut count, mut caps, mut prepared) =
        prepared_draft_http_fixture().await;
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
    Arc::make_mut(caps.chat_models.get_mut(&params.model_rec.id).unwrap()).max_output_tokens =
        Some(2048);
    crate::global_context::tests::install_stamped_caps(&app.gcx, Arc::new(caps), now).await;
    let send = with_provider_scope(
        Some(scope.clone()),
        send_http_stream_request_with_progress(&app, &params, &mut prepared, None),
    );
    let (result, ()) = tokio::time::timeout(DEADLINE, async {
        tokio::join!(send, async {
            let (mut socket, request) = read_request(&listener).await;
            let (_, body) = request.split_once("\r\n\r\n").unwrap();
            let body: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(body["max_output_tokens"], 4096);
            assert_eq!(count.try_recv(), Ok(()));
            reply(&mut socket, "200 OK", SSE, COMPLETED).await;
        })
    })
    .await
    .unwrap();
    assert!(result.is_ok());
    assert!(scope.admitted.load(Ordering::Acquire));
}

#[tokio::test]
async fn x1_draft_http_transport_refuses_a_changed_endpoint_after_preparation() {
    let (listener, app, params, scope, mut count, _, mut prepared) =
        prepared_draft_http_fixture().await;
    let replacement = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1/responses", replacement.local_addr().unwrap());
    install_endpoint(&app, &params.model_rec, endpoint).await;
    let send = with_provider_scope(
        Some(scope.clone()),
        send_http_stream_request_with_progress(&app, &params, &mut prepared, None),
    );
    let error = tokio::time::timeout(DEADLINE, async {
        tokio::select! {
            biased;
            _ = listener.accept() => panic!("draft reached the superseded endpoint"),
            _ = replacement.accept() => panic!("draft was redirected to the replacement endpoint"),
            result = send => result.err().expect("changed endpoint must refuse dispatch"),
        }
    })
    .await
    .unwrap();
    assert!(
        error.message == SETTINGS_DISPATCH_REFUSED
            || error
                .message
                .contains("Provider configuration changed before dispatch"),
        "{error:?}"
    );
    assert_not_dispatched(&scope, &mut count, &listener);
}

fn apply_benign_settings(session: &mut ChatSession) {
    let before = session.settings_revision();
    assert!(
        crate::chat::queue::apply_live_setparams_patch(session, &json!({"boost_reasoning": true}))
            .0
    );
    assert_ne!(session.settings_revision(), before);
}

#[tokio::test]
async fn http_transport_admits_after_benign_settings_edit() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (app, params, scope, mut count) =
        http_fixture(&listener, "versioned-http-edit", false).await;
    let mut prepared = with_provider_scope(
        Some(scope.clone()),
        prepare_llm_stream_request(&app, &params, None, None),
    )
    .await
    .unwrap()
    .unwrap();
    let progress_session = Arc::new(Mutex::new(ChatSession::new("progress".into())));
    let progress = StreamProgress::new(&progress_session, 1, "draft".into());
    let parked = progress_session.lock().await;
    let send = with_provider_scope(
        Some(scope.clone()),
        send_http_stream_request_with_progress(&app, &params, &mut prepared, Some(&progress)),
    );
    tokio::pin!(send);
    assert!(futures::poll!(&mut send).is_pending());
    apply_benign_settings(&mut *scope.session.lock().await);
    assert_not_dispatched(&scope, &mut count, &listener);
    drop(parked);
    let (result, ()) = tokio::time::timeout(DEADLINE, async {
        tokio::join!(send, async {
            let (mut socket, request) = read_request(&listener).await;
            assert!(request.starts_with("POST /v1/responses HTTP/1.1\r\n"));
            assert!(request.contains("hello"));
            assert_eq!(count.try_recv(), Ok(()));
            reply(&mut socket, "200 OK", SSE, COMPLETED).await;
        })
    })
    .await
    .unwrap();
    assert!(result.is_ok());
    assert!(scope.admitted.load(Ordering::Acquire));
    assert!(listener.accept().now_or_never().is_none());
}

fn command_credential(dir: &tempfile::TempDir) -> refact_core::provider_types::CredentialSpec {
    #[cfg(not(windows))]
    let (command, args) = ("sh", ["-c", "echo hit >> calls; echo fixture-command-key"]);
    #[cfg(windows)]
    let (command, args) = ("cmd", ["/C", ">>calls echo hit&&echo fixture-command-key"]);
    serde_json::from_value(
        json!({"type":"command", "command":command, "args":args, "cwd":dir.path()}),
    )
    .unwrap()
}

async fn run(
    app: AppState,
    params: StreamRunParams,
    scope: ProviderScope,
) -> Result<LlmStreamOutcome, LlmStreamError> {
    with_provider_scope(
        Some(scope),
        run_llm_stream(app, params, &mut ReplayCollector::default()),
    )
    .await
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn stop_before_handoff_never_runs_credential_or_reaches_wire() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (app, mut params, scope, mut count) =
        http_fixture(&listener, "versioned-stop-before", false).await;
    let dir = tempfile::tempdir().unwrap();
    let calls = dir.path().join("calls");
    params.model_rec.api_key.clear();
    params.model_rec.credential = Some(command_credential(&dir));
    install_endpoint(&app, &params.model_rec, params.model_rec.endpoint.clone()).await;
    let progress_session = Arc::new(Mutex::new(ChatSession::new("progress".into())));
    let progress = StreamProgress::new(&progress_session, 1, "draft".into());
    let parked = progress_session.lock().await;
    let mut collector = ReplayCollector::default();
    let stream = with_provider_scope(
        Some(scope.clone()),
        run_llm_stream_with_prepare_started(
            app,
            params,
            &mut collector,
            None,
            Some(progress),
            None,
        ),
    );
    tokio::pin!(stream);
    assert!(futures::poll!(&mut stream).is_pending());
    assert_not_dispatched(&scope, &mut count, &listener);
    assert!(!calls.exists());
    scope.session.lock().await.abort_stream();
    drop(parked);
    let error = tokio::time::timeout(DEADLINE, stream)
        .await
        .unwrap()
        .err()
        .expect("Stop must cancel dispatch");
    assert_eq!(error.message, ABORT_ERROR_MESSAGE);
    assert!(error.retry_decision().is_user_cancelled());
    assert!(!error.partial_output_emitted);
    assert_not_dispatched(&scope, &mut count, &listener);
    assert!(
        !calls.exists(),
        "Stop must not spawn the credential command"
    );
}

struct PartialOutput(Option<oneshot::Sender<()>>);

impl StreamCollector for PartialOutput {
    fn on_delta_ops(&mut self, _: usize, ops: Vec<DeltaOp>) {
        if ops
            .iter()
            .any(|op| matches!(op, DeltaOp::AppendContent { text } if text == "started"))
        {
            if let Some(sender) = self.0.take() {
                sender.send(()).unwrap();
            }
        }
    }

    fn on_usage(&mut self, _: &ChatUsage) {}

    fn on_finish(&mut self, _: usize, _: Option<String>) {}
}

#[tokio::test]
async fn stop_after_handoff_is_interrupted_and_never_resends() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (app, params, scope, mut count) =
        http_fixture(&listener, "versioned-stop-after", false).await;
    let (output, observed) = oneshot::channel();
    let mut collector = PartialOutput(Some(output));
    let stream = with_provider_scope(
        Some(scope.clone()),
        run_llm_stream(app, params, &mut collector),
    );
    let peer = async {
        let (mut socket, request) = read_request(&listener).await;
        assert!(request.starts_with("POST /v1/responses HTTP/1.1\r\n"));
        assert!(request.contains("hello"));
        assert_eq!(count.try_recv(), Ok(()));
        socket
            .write_all(
                concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 4096\r\n\r\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"started\"}\n\n",
        )
                .as_bytes(),
            )
            .await
            .unwrap();
        observed.await.unwrap();
        scope.session.lock().await.abort_stream();
        socket
    };
    let (result, _open_socket) =
        tokio::time::timeout(DEADLINE, async { tokio::join!(stream, peer) })
            .await
            .unwrap();
    let error = result
        .err()
        .expect("Stop after model output must interrupt the stream");
    assert_eq!(error.message, ABORT_ERROR_MESSAGE);
    assert!(error.retry_decision().is_user_cancelled());
    assert!(error.partial_output_emitted);
    assert!(scope.admitted.load(Ordering::Acquire));
    assert!(listener.accept().now_or_never().is_none());
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn redirect_and_auth_rejection_each_make_one_physical_request() {
    for (provider, status) in [
        ("versioned-redirect", "307 Temporary Redirect"),
        ("versioned-forbidden", "403 Forbidden"),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (app, mut params, scope, mut count) = http_fixture(&listener, provider, false).await;
        let dir = tempfile::tempdir().unwrap();
        let calls = dir.path().join("calls");
        params.model_rec.api_key.clear();
        params.model_rec.credential = Some(command_credential(&dir));
        install_endpoint(&app, &params.model_rec, params.model_rec.endpoint.clone()).await;
        let result = tokio::time::timeout(DEADLINE, async {
            let stream = run(app, params, scope.clone());
            tokio::pin!(stream);
            let (mut socket, request) = tokio::select! {
                result = &mut stream => panic!("stream failed before the first request: {:?}", result.err()),
                request = read_request(&listener) => request,
            };
            assert!(request.starts_with("POST /v1/responses HTTP/1.1\r\n"));
            assert!(request.to_ascii_lowercase().contains(&format!("authorization: bearer {COMMAND_BEARER}\r\n")));
            assert!(request.contains("hello"));
            assert_eq!(count.try_recv(), Ok(()));
            let headers = format!("{SSE}Location: http://{}/sink\r\n", target.local_addr().unwrap());
            reply(&mut socket, status, &headers, COMMAND_BEARER).await;
            tokio::select! {
                biased;
                _ = target.accept() => panic!("{status} followed a redirect"),
                _ = listener.accept() => panic!("{status} triggered an automatic resend"),
                result = stream => result,
            }
        }).await.unwrap();
        let error = result
            .err()
            .expect("non-success status must not complete a stream");
        assert!(
            error.message.contains(status)
                || error.message.starts_with("Provider redirect refused"),
            "{}",
            error.message
        );
        assert!(!error.message.contains(COMMAND_BEARER));
        assert!(scope.admitted.load(Ordering::Acquire));
        assert_eq!(
            std::fs::read_to_string(calls)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            ["hit"]
        );
        assert!(listener.accept().now_or_never().is_none());
        assert!(target.accept().now_or_never().is_none());
        crate::providers::credential::invalidate(provider);
    }
}

async fn exercise_cloud_boundary(change: Option<AuthorityChange>) {
    use refact_core::claude_backend::{ClaudeAuthType, ClaudeBackend, ClaudeTransportConfig};

    let provider = "versioned-cloud";
    let app = tests::app_with_privacy_policy(tests::privacy_policy(provider)).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut model = tests::model_record(provider);
    model.wire_format = WireFormat::AnthropicMessages;
    let origin = format!("http://{}", listener.local_addr().unwrap());
    model.endpoint = format!("{origin}/v1/messages");
    model.api_key = STATIC_BEARER.into();
    let config = ClaudeTransportConfig {
        backend: ClaudeBackend::Custom,
        auth_type: ClaudeAuthType::ApiKey,
        api_key: Some(STATIC_BEARER.into()),
        base_url: Some(origin),
        ..Default::default()
    };
    let mut params = tests::controlled_params(&model, None, None);
    install_endpoint(&app, &model, model.endpoint.clone()).await;
    let (scope, mut count) = scoped_chat(&app, &mut params).await;
    let prepared = with_provider_scope(
        Some(scope.clone()),
        prepare_llm_stream_request(&app, &params, None, None),
    )
    .await
    .unwrap()
    .unwrap();
    let progress_session = Arc::new(Mutex::new(ChatSession::new("progress".into())));
    let progress = StreamProgress::new(&progress_session, 1, "draft".into());
    let parked = progress_session.lock().await;
    let send = with_provider_scope(
        Some(scope.clone()),
        REQUEST_FENCE.scope(
            prepared.fence.clone(),
            send_claude_cloud_request_with_progress(&params, &prepared, &config, Some(&progress)),
        ),
    );
    tokio::pin!(send);
    assert!(futures::poll!(&mut send).is_pending());
    assert_not_dispatched(&scope, &mut count, &listener);
    if let Some(change) = change {
        change.apply(&app, &scope, &model, &listener).await;
    }
    drop(parked);
    if let Some(change) =
        change.filter(|change| !matches!(change, AuthorityChange::PrivacyIdentity))
    {
        let result = tokio::time::timeout(DEADLINE, async {
            tokio::select! {
                biased;
                _ = listener.accept() => panic!("stale cloud request reached the wire: {change:?}"),
                result = send => result,
            }
        })
        .await
        .unwrap();
        let error = result.unwrap_err();
        assert_eq!(error, SETTINGS_DISPATCH_REFUSED, "{change:?}");
        assert_not_dispatched(&scope, &mut count, &listener);
    } else {
        if change.is_none() {
            apply_benign_settings(&mut *scope.session.lock().await);
        }
        let (result, ()) = tokio::time::timeout(DEADLINE, async {
            tokio::join!(send, async {
                let (mut socket, request) = read_request(&listener).await;
                assert!(request.starts_with("POST /v1/messages HTTP/1.1\r\n"));
                assert!(request
                    .to_ascii_lowercase()
                    .contains(&format!("x-api-key: {STATIC_BEARER}\r\n")));
                assert!(request.contains("hello"));
                assert_eq!(count.try_recv(), Ok(()));
                reply(&mut socket, "200 OK", SSE, "").await;
            })
        })
        .await
        .unwrap();
        assert_eq!(result.unwrap().status(), reqwest::StatusCode::OK);
        assert!(scope.admitted.load(Ordering::Acquire));
        assert!(listener.accept().now_or_never().is_none());
    }
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn cloud_transport_sends_after_privacy_drift_during_credential_preparation() {
    exercise_cloud_boundary(Some(AuthorityChange::PrivacyIdentity)).await;
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn cloud_transport_allows_benign_settings_edit_after_credential_preparation() {
    exercise_cloud_boundary(None).await;
}

async fn exercise_ws_prewarm(change: Option<AuthorityChange>) {
    let provider = "versioned-ws";
    let app = tests::app_with_privacy_policy(tests::privacy_policy(provider)).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/", listener.local_addr().unwrap());
    let mut model = tests::model_record(provider);
    model.endpoint = endpoint.clone();
    model.wire_format = WireFormat::OpenaiResponses;
    let mut params = tests::controlled_params(&model, None, None);
    install_endpoint(&app, &model, model.endpoint.clone()).await;
    let (scope, mut count) = scoped_chat(&app, &mut params).await;
    let prepared = with_provider_scope(
        Some(scope.clone()),
        prepare_llm_stream_request(&app, &params, None, None),
    )
    .await
    .unwrap()
    .unwrap();
    let mut collector = ReplayCollector::default();
    let mut partial_output_emitted = false;
    let worker = with_provider_scope(
        Some(scope.clone()),
        REQUEST_FENCE.scope(
            prepared.fence.clone(),
            run_codex_websocket_job(
                &app,
                &params,
                &endpoint,
                HttpParts {
                    url: endpoint.clone(),
                    headers: Default::default(),
                    body: json!({"input":"prewarm prompt"}),
                },
                DEADLINE,
                None,
                &mut collector,
                &mut partial_output_emitted,
            ),
        ),
    );
    let refuses = matches!(change, Some(AuthorityChange::ExternalReload));
    let peer = async {
        let completed = r#"{"type":"response.completed","response":{"id":"response_1","status":"completed","output":[]}}"#;
        let (tcp, _) = listener.accept().await.unwrap();
        assert_eq!(count.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        let mut live = scope.session.lock().await;
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        assert_eq!(count.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        match change {
            Some(AuthorityChange::ExternalReload) => {
                live.external_reload_pending = Some(ExternalReloadPending::update(
                    TrajectorySourceIdentity::Normal,
                ));
            }
            Some(AuthorityChange::PrivacyEpoch) => {
                crate::privacy::classification_cache::invalidate(&app.gcx)
            }
            None => apply_benign_settings(&mut live),
            other => unreachable!("unsupported WS boundary mutation: {other:?}"),
        }
        drop(live);
        let first = ws.next().await;
        if refuses {
            assert!(!matches!(first, Some(Ok(frame)) if frame.is_text() || frame.is_binary()));
            assert_eq!(count.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        } else {
            let frame = first.unwrap().unwrap();
            let body: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            assert_ne!(body["generate"], false);
            assert_eq!(body["input"], "prewarm prompt");
            assert_eq!(count.try_recv(), Ok(()));
            app.gcx.client_state_refresh.caps_changed();
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                completed.into(),
            ))
            .await
            .unwrap();
        }
    };
    let (outcome, ()) = tokio::time::timeout(DEADLINE, async { tokio::join!(worker, peer) })
        .await
        .unwrap();
    if refuses {
        assert_eq!(outcome.err().unwrap(), SETTINGS_DISPATCH_REFUSED);
        assert!(!scope.admitted.load(Ordering::Acquire));
    } else {
        assert!(outcome.is_ok());
        assert!(scope.admitted.load(Ordering::Acquire));
    }
    if refuses {
        assert!(!partial_output_emitted);
    }
    assert!(listener.accept().now_or_never().is_none());
}

/// How the peer of a Codex send ends it after reading the prompt frame, before any
/// response event.
#[derive(Clone, Copy, Debug)]
enum LostAfterFrame {
    Close,
    Stall,
    /// A binary frame that is not UTF-8.
    NonUtf8Binary,
    /// A text frame whose JSON is cut short.
    TruncatedJson,
}

/// Restores the runtime settings a test changed.
struct RestoreRuntimeSettings(crate::runtime_settings::TrajectoryRuntimeSettings);

impl Drop for RestoreRuntimeSettings {
    fn drop(&mut self) {
        crate::runtime_settings::install_live(&self.0);
    }
}

/// A scoped Codex send through its worker, with `peer` playing the provider.
async fn scoped_codex_send<P: std::future::Future>(
    peer: impl FnOnce(TcpListener) -> P,
) -> (Result<Vec<ChoiceFinal>, String>, P::Output) {
    codex_send(true, peer).await
}

/// A Codex send through its worker, with `peer` playing the provider. `scoped` sends it
/// with the provider scope of a dispatched turn; otherwise it has none, as an ordinary
/// regenerate's send.
async fn codex_send<P: std::future::Future>(
    scoped: bool,
    peer: impl FnOnce(TcpListener) -> P,
) -> (Result<Vec<ChoiceFinal>, String>, P::Output) {
    let provider = "versioned-ws-lost";
    let app = tests::app_with_privacy_policy(tests::privacy_policy(provider)).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/", listener.local_addr().unwrap());
    let mut model = tests::model_record(provider);
    model.endpoint = endpoint.clone();
    model.wire_format = WireFormat::OpenaiResponses;
    let mut params = tests::controlled_params(&model, None, None);
    install_endpoint(&app, &model, model.endpoint.clone()).await;
    let (scope, _count) = scoped_chat(&app, &mut params).await;
    let prepared = with_provider_scope(
        Some(scope.clone()),
        prepare_llm_stream_request(&app, &params, None, None),
    )
    .await
    .unwrap()
    .unwrap();
    let mut collector = ReplayCollector::default();
    let mut partial_output_emitted = false;
    let send = with_provider_scope(
        scoped.then(|| scope.clone()),
        REQUEST_FENCE.scope(
            prepared.fence.clone(),
            run_codex_websocket_job(
                &app,
                &params,
                &endpoint,
                HttpParts {
                    url: endpoint.clone(),
                    headers: Default::default(),
                    body: json!({"input":"prompt"}),
                },
                DEADLINE,
                None,
                &mut collector,
                &mut partial_output_emitted,
            ),
        ),
    );
    tokio::time::timeout(DEADLINE * 3, async { tokio::join!(send, peer(listener)) })
        .await
        .expect("the Codex send must finish")
}

/// Ends a Codex send with `end` once the peer has read its prompt frame, checks that
/// nothing went out again, and returns the error the send failed with.
async fn codex_send_lost_after_the_frame(scoped: bool, end: LostAfterFrame) -> String {
    use tokio_tungstenite::tungstenite::Message;
    let _restore = matches!(end, LostAfterFrame::Stall).then(|| {
        let current = crate::runtime_settings::current();
        crate::runtime_settings::install_live(
            &crate::runtime_settings::TrajectoryRuntimeSettings {
                stream_idle_timeout_secs: 1,
                ..current.clone()
            },
        );
        RestoreRuntimeSettings(current)
    });
    let (result, (listener, mut ws)) = codex_send(scoped, |listener| async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let frame = ws.next().await.unwrap().unwrap();
        let request: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        assert_eq!(request["type"], "response.create");
        assert_eq!(request["input"], "prompt");
        match end {
            LostAfterFrame::Close => ws.close(None).await.unwrap(),
            LostAfterFrame::Stall => {}
            LostAfterFrame::NonUtf8Binary => ws
                .send(Message::Binary(vec![0xff, 0xfe, 0xfd].into()))
                .await
                .unwrap(),
            LostAfterFrame::TruncatedJson => ws
                .send(Message::Text(
                    r#"{"type":"response.created","response":{"id":"resp_"#.into(),
                ))
                .await
                .unwrap(),
        }
        (listener, ws)
    })
    .await;
    let error = result
        .err()
        .unwrap_or_else(|| panic!("{end:?}: the send must fail"));
    // Check all frames until close, not just the first one (which could be control traffic).
    tokio::time::timeout(DEADLINE, async {
        while let Some(Ok(frame)) = ws.next().await {
            assert!(
                !frame.is_text() && !frame.is_binary(),
                "{end:?}: the prompt was resent"
            );
            if frame.is_close() {
                break;
            }
        }
    })
    .await
    .expect("the socket must end");
    assert!(
        listener.accept().now_or_never().is_none(),
        "{end:?}: a second socket was opened"
    );
    error
}

async fn scoped_codex_send_lost_after_the_frame(end: LostAfterFrame) {
    let error = codex_send_lost_after_the_frame(true, end).await;
    assert_eq!(error, DELIVERY_UNKNOWN, "{end:?}");
    assert!(
        !LlmStreamError::from(error).permits_automatic_retry(),
        "{end:?}"
    );
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn scoped_codex_send_closed_after_its_frame_is_unknown_delivery() {
    scoped_codex_send_lost_after_the_frame(LostAfterFrame::Close).await;
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn scoped_codex_send_stalled_after_its_frame_is_unknown_delivery() {
    scoped_codex_send_lost_after_the_frame(LostAfterFrame::Stall).await;
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn scoped_codex_send_answered_by_a_non_utf8_binary_frame_is_unknown_delivery() {
    scoped_codex_send_lost_after_the_frame(LostAfterFrame::NonUtf8Binary).await;
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn scoped_codex_send_answered_by_a_truncated_json_frame_is_unknown_delivery() {
    scoped_codex_send_lost_after_the_frame(LostAfterFrame::TruncatedJson).await;
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn unscoped_codex_send_answered_by_a_truncated_json_frame_keeps_its_message() {
    // Without a provider scope, as for an ordinary regenerate, the frame's own message
    // stands and the retry policy classifies it as it reads, as base HTTP does.
    let error = codex_send_lost_after_the_frame(false, LostAfterFrame::TruncatedJson).await;
    assert!(
        error.starts_with("Malformed stream chunk: EOF while parsing"),
        "{error}"
    );
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn scoped_codex_handshake_refusal_before_the_frame_keeps_its_retry() {
    let (result, ()) = scoped_codex_send(|listener| async move {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        let mut chunk = [0; 1024];
        while !head.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
            let read = tcp.read(&mut chunk).await.unwrap();
            assert_ne!(read, 0);
            head.extend_from_slice(&chunk[..read]);
        }
        tcp.write_all(
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    })
    .await;
    let error = LlmStreamError::from(result.err().expect("the refused handshake must fail"));
    assert!(error.message.contains("handshake rejected"), "{error}");
    // No frame was written, so the refusal keeps its retry.
    assert!(error.permits_automatic_retry(), "{error}");
    assert!(error.retry_decision().is_retryable_transient(), "{error}");
}

#[tokio::test]
async fn ws_worker_rechecks_pin_after_handshake_before_prewarm() {
    exercise_ws_prewarm(Some(AuthorityChange::ExternalReload)).await;
}

#[tokio::test]
async fn ws_admits_before_the_first_generating_frame() {
    exercise_ws_prewarm(None).await;
}

#[tokio::test]
async fn ws_worker_sends_after_privacy_drift_during_upgrade() {
    exercise_ws_prewarm(Some(AuthorityChange::PrivacyEpoch)).await;
}

async fn exercise_prepared_codex_while_provider_writer_is_held(revoke: bool) {
    let provider = "openai_codex";
    let app = tests::app_with_privacy_policy(tests::privacy_policy(provider)).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/", listener.local_addr().unwrap());
    let epoch = {
        let mut registry = app.model.providers.write().await;
        registry.add(Box::new(
            crate::providers::openai_codex::OpenAICodexProvider::default(),
        ));
        registry.auth_epoch(provider).unwrap()
    };
    let mut model = tests::model_record(provider);
    model.endpoint = "https://chatgpt.com/backend-api/codex/responses".into();
    model.wire_format = WireFormat::OpenaiResponses;
    model.extra_headers.insert(
        crate::providers::oauth_refresh::OAUTH_AUTH_EPOCH_HEADER.into(),
        epoch.to_string(),
    );
    let mut params = tests::controlled_params(&model, None, None);
    let (scope, mut count) = scoped_chat(&app, &mut params).await;
    let prepared = with_provider_scope(
        Some(scope.clone()),
        prepare_llm_stream_request(&app, &params, None, None),
    )
    .await
    .unwrap()
    .unwrap();
    let mut writer = app.model.providers.write().await;
    if revoke {
        writer.advance_auth_epoch(provider);
        assert_ne!(writer.auth_epoch(provider), Some(epoch));
    }
    let mut collector = ReplayCollector::default();
    let mut partial_output_emitted = false;
    let worker = with_provider_scope(
        Some(scope.clone()),
        REQUEST_FENCE.scope(
            prepared.fence.clone(),
            run_codex_websocket_job(
                &app,
                &params,
                &endpoint,
                HttpParts {
                    url: endpoint.clone(),
                    headers: Default::default(),
                    body: json!({"input":"prepared prompt"}),
                },
                DEADLINE,
                None,
                &mut collector,
                &mut partial_output_emitted,
            ),
        ),
    );
    if revoke {
        let result = tokio::time::timeout(DEADLINE, async {
            tokio::select! {
                biased;
                _ = listener.accept() => panic!("revoked Codex credential reached the handshake"),
                result = worker => result,
            }
        })
        .await
        .unwrap();
        assert_eq!(
            result.err().expect("revoked OAuth must refuse dispatch"),
            "Codex OAuth credentials changed before dispatch",
        );
        assert_not_dispatched(&scope, &mut count, &listener);
        assert!(!partial_output_emitted);
    } else {
        let (result, ()) = tokio::time::timeout(DEADLINE, async {
            tokio::join!(worker, async {
                let (tcp, _) = listener.accept().await.unwrap();
                assert_eq!(count.try_recv(), Err(oneshot::error::TryRecvError::Empty));
                let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                let frame = ws.next().await.unwrap().unwrap();
                let body: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                assert_eq!(body["input"], "prepared prompt");
                assert_eq!(count.try_recv(), Ok(()));
                ws.send(tokio_tungstenite::tungstenite::Message::Text(
                    COMPLETED.trim_start_matches("data: ").trim().into(),
                ))
                .await
                .unwrap();
            })
        })
        .await
        .unwrap();
        assert!(result.is_ok(), "{:?}", result.err());
        assert!(scope.admitted.load(Ordering::Acquire));
    }
    drop(writer);
}

#[tokio::test]
async fn prepared_codex_websocket_admits_while_provider_registry_writer_is_held() {
    exercise_prepared_codex_while_provider_writer_is_held(false).await;
}

#[tokio::test]
async fn prepared_codex_websocket_refuses_revoked_oauth_while_provider_registry_writer_is_held() {
    exercise_prepared_codex_while_provider_writer_is_held(true).await;
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn definitive_401_refreshes_once_unless_stopped() {
    for stop in [false, true] {
        let provider = if stop {
            "versioned-401-stop"
        } else {
            "versioned-401-refresh"
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (app, mut params, scope, _) = http_fixture(&listener, provider, false).await;
        let dir = tempfile::tempdir().unwrap();
        let calls = dir.path().join("calls");
        // Block the refresh until the test has canceled the stream. A fixed
        // sleep races with the test, and cmd's timeout cannot use null stdin.
        if stop {
            std::fs::write(dir.path().join("hold-refresh"), "").unwrap();
        }
        #[cfg(not(windows))]
        let (program, args) = (
            "sh",
            vec!["-c", "echo hit >> calls; if test -f first; then while test -f hold-refresh; do sleep 0.05; done; echo refreshed-key; else touch first; echo fixture-command-key; fi"],
        );
        #[cfg(windows)]
        let (program, args) = {
            std::fs::write(
                dir.path().join("credential-fixture.cmd"),
                concat!(
                    "@echo off\r\n",
                    ">>calls echo hit\r\n",
                    "if exist first goto refresh\r\n",
                    "type nul >first\r\n",
                    "echo fixture-command-key\r\n",
                    "exit /b 0\r\n",
                    ":refresh\r\n",
                    "if not exist hold-refresh goto ready\r\n",
                    "ping.exe -n 2 127.0.0.1 >nul\r\n",
                    "goto refresh\r\n",
                    ":ready\r\n",
                    "echo refreshed-key\r\n",
                ),
            )
            .unwrap();
            ("cmd", vec!["/D", "/C", "credential-fixture.cmd"])
        };
        params.model_rec.api_key.clear();
        params.model_rec.credential = Some(
            serde_json::from_value(
                json!({"type":"command", "command":program, "args":args, "cwd":dir.path()}),
            )
            .unwrap(),
        );
        install_endpoint(&app, &params.model_rec, params.model_rec.endpoint.clone()).await;
        let outcome = tokio::time::timeout(DEADLINE, async {
            let stream = run(app, params, scope.clone());
            tokio::pin!(stream);
            let (mut socket, first) = tokio::select! {
                request = read_request(&listener) => request,
                _ = &mut stream => panic!("stream finished before the initial credential reached the wire"),
            };
            assert!(first
                .to_ascii_lowercase()
                .contains("authorization: bearer fixture-command-key"));
            reply(&mut socket, "401 Unauthorized", "", "denied").await;
            if stop {
                tokio::select! {
                    _ = async {
                        while std::fs::read_to_string(&calls).unwrap().lines().count() < 2 {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    } => {}
                    _ = &mut stream => panic!("stream finished before credential refresh was canceled"),
                }
                scope.session.lock().await.abort_stream();
            } else {
                let (mut socket, second) = tokio::select! {
                    request = read_request(&listener) => request,
                    _ = &mut stream => panic!("stream finished before the refreshed credential reached the wire"),
                };
                assert!(second.starts_with("POST /v1/responses HTTP/1.1"));
                assert!(second
                    .to_ascii_lowercase()
                    .contains("authorization: bearer refreshed-key"));
                let first_body = first.split_once("\r\n\r\n").unwrap().1;
                let second_body = second.split_once("\r\n\r\n").unwrap().1;
                assert!(first_body.contains("hello"));
                assert_eq!(second_body, first_body, "refresh must not change wire bytes");
                reply(&mut socket, "200 OK", SSE, COMPLETED).await;
            }
            stream.await
        })
        .await
        .unwrap();
        if stop {
            assert_eq!(outcome.err().unwrap().message, ABORT_ERROR_MESSAGE);
        } else {
            assert!(outcome.is_ok());
        }
        assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 2);
        assert!(listener.accept().now_or_never().is_none());
        crate::providers::credential::invalidate(provider);
    }
}

#[tokio::test]
async fn scoped_header_timeout_reports_unknown_delivery_without_resending() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (app, params, scope, _) = http_fixture(&listener, "versioned-headers-lost", false).await;
    let mut prepared = with_provider_scope(
        Some(scope.clone()),
        prepare_llm_stream_request(&app, &params, None, None),
    )
    .await
    .unwrap()
    .unwrap();
    prepared.header_deadline = Some(Duration::from_millis(250));
    let send = with_provider_scope(
        Some(scope),
        send_http_stream_request_with_progress(&app, &params, &mut prepared, None),
    );
    let (outcome, (_socket, request)) = tokio::time::timeout(DEADLINE, async {
        tokio::join!(send, read_request(&listener))
    })
    .await
    .unwrap();
    assert!(request.contains("hello"));
    let error = outcome.err().unwrap();
    assert_eq!(error.message, DELIVERY_UNKNOWN);
    assert!(!error.retry_decision().is_retryable_transient());
    assert!(listener.accept().now_or_never().is_none());
}

#[tokio::test]
async fn privacy_change_while_admission_waits_does_not_block_generation_or_count() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (app, mut params, scope, wake) =
        http_fixture(&listener, "versioned-held-admission", false).await;
    configure_count_fixture(&app, &listener, &mut params).await;
    let prepared = with_provider_scope(
        Some(scope.clone()),
        prepare_llm_stream_request(&app, &params, None, None),
    )
    .await
    .unwrap()
    .unwrap();
    let handoff = CountHandoff::default();
    let count = spawn_scoped_count(&app, &params, &scope, wake, &handoff);
    let live = scope.session.lock().await;
    let send = with_provider_scope(
        Some(scope.clone()),
        handoff.scope(REQUEST_FENCE.scope(
            prepared.fence.clone(),
            send_llm_http_stream_attempts(
                &prepared,
                &params,
                prepared.http_parts.headers.clone(),
                None,
                None,
            ),
        )),
    );
    tokio::pin!(send);
    assert!(
        futures::poll!(&mut send).is_pending(),
        "session guard holds admission"
    );
    crate::privacy::classification_cache::invalidate(&app.gcx);
    drop(live);

    let peer = async {
        let serve = |mut socket, request: String| async move {
            if request.starts_with("POST /v1/messages/count_tokens ") {
                reply(
                    &mut socket,
                    "200 OK",
                    "Content-Type: application/json\r\n",
                    r#"{"input_tokens":42}"#,
                )
                .await;
                true
            } else {
                assert!(request.starts_with("POST /v1/messages "));
                reply(&mut socket, "200 OK", "", "").await;
                false
            }
        };
        let (first, first_request) = read_request(&listener).await;
        let first_was_count = serve(first, first_request).await;
        let (second, second_request) = read_request(&listener).await;
        let second_was_count = serve(second, second_request).await;
        assert_ne!(first_was_count, second_was_count);
    };
    let (result, count, ()) =
        tokio::time::timeout(DEADLINE, async { tokio::join!(send, count, peer) })
            .await
            .unwrap();
    assert!(result.is_ok());
    assert_eq!(count.unwrap().unwrap().usage.prompt_tokens, 42);
    assert!(scope.admitted.load(Ordering::Acquire));
    assert!(listener.accept().now_or_never().is_none());
}

async fn configure_count_fixture(
    app: &AppState,
    listener: &TcpListener,
    params: &mut StreamRunParams,
) {
    params.model_rec.endpoint = format!("http://{}/v1/messages", listener.local_addr().unwrap());
    params.model_rec.wire_format = WireFormat::AnthropicMessages;
    params.model_rec.tokenizer = refact_core::model_caps::ANTHROPIC_CLOUD_TOKENIZER.into();
    install_endpoint(app, &params.model_rec, params.model_rec.endpoint.clone()).await;
}

fn spawn_scoped_count(
    app: &AppState,
    params: &StreamRunParams,
    scope: &ProviderScope,
    wake: oneshot::Receiver<()>,
    handoff: &CountHandoff,
) -> tokio::task::JoinHandle<Option<crate::chat::cloud_token_count::CloudInputTokenCount>> {
    crate::chat::cloud_token_count::spawn_input_token_count_task(
        app.gcx.clone(),
        app.runtime.http_client.clone(),
        &params.llm_request,
        &params.model_rec,
        None,
        Some(crate::chat::cloud_token_count::ScopedCount {
            scope: scope.clone(),
            wake,
            handoff: handoff.clone(),
        }),
        None,
        params.abort_flag.clone().unwrap(),
    )
    .expect("fixture selects the external counter")
}

#[tokio::test]
async fn admitted_wake_cannot_authorize_count_after_auth_retry_boundary_or_stop() {
    for stopped in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (app, mut params, scope, wake) =
            http_fixture(&listener, "versioned-old-count", false).await;
        configure_count_fixture(&app, &listener, &mut params).await;
        let mut prepared = with_provider_scope(
            Some(scope.clone()),
            prepare_llm_stream_request(&app, &params, None, None),
        )
        .await
        .unwrap()
        .unwrap();
        let handoff = CountHandoff::default();
        let send = with_provider_scope(
            Some(scope.clone()),
            handoff.scope(send_http_stream_request_with_progress(
                &app,
                &params,
                &mut prepared,
                None,
            )),
        );
        let peer = async {
            let (mut socket, request) = read_request(&listener).await;
            assert!(request.starts_with("POST /v1/messages "));
            let status = if stopped {
                "200 OK"
            } else {
                "401 Unauthorized"
            };
            reply(&mut socket, status, "", "").await;
        };
        let (result, ()) = tokio::time::timeout(DEADLINE, async { tokio::join!(send, peer) })
            .await
            .unwrap();
        assert_eq!(result.is_ok(), stopped);
        assert!(scope.admitted.load(Ordering::Acquire));
        let session = scope.session.lock().await;
        let registry = app.model.providers.read().await;
        if stopped {
            assert!(
                handoff.verify(&registry).is_ok(),
                "only Stop invalidates this count"
            );
            params
                .abort_flag
                .as_ref()
                .unwrap()
                .store(true, Ordering::Release);
        } else {
            assert!(
                handoff.verify(&registry).is_err(),
                "a rejection revokes the old count authority"
            );
        }
        drop(registry);
        drop(session);
        let count = spawn_scoped_count(&app, &params, &scope, wake, &handoff);
        assert!(tokio::time::timeout(DEADLINE, count)
            .await
            .unwrap()
            .unwrap()
            .is_none());
        assert!(
            listener.accept().now_or_never().is_none(),
            "old wake must not send a count"
        );
    }
}

#[tokio::test]
async fn stale_auxiliary_count_does_not_reject_the_dispatched_send() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (app, mut params, scope, wake) =
        http_fixture(&listener, "versioned-count-repin", false).await;
    configure_count_fixture(&app, &listener, &mut params).await;
    let mut prepared = with_provider_scope(
        Some(scope.clone()),
        prepare_llm_stream_request(&app, &params, None, None),
    )
    .await
    .unwrap()
    .unwrap();
    let handoff = CountHandoff::default();
    let send = with_provider_scope(
        Some(scope.clone()),
        handoff.scope(send_http_stream_request_with_progress(
            &app,
            &params,
            &mut prepared,
            None,
        )),
    );
    let peer = async {
        let (mut socket, _) = read_request(&listener).await;
        reply(&mut socket, "200 OK", "", "").await;
    };
    let (result, ()) = tokio::time::timeout(DEADLINE, async { tokio::join!(send, peer) })
        .await
        .unwrap();
    assert!(result.is_ok());
    assert!(handoff.is_current());
    let mut events = scope.session.lock().await.subscribe();
    let alternate = TcpListener::bind("127.0.0.1:0").await.unwrap();
    install_endpoint(
        &app,
        &params.model_rec,
        format!("http://{}/v1/messages", alternate.local_addr().unwrap()),
    )
    .await;
    let count = spawn_scoped_count(&app, &params, &scope, wake, &handoff);
    assert!(tokio::time::timeout(DEADLINE, count)
        .await
        .unwrap()
        .unwrap()
        .is_none());
    assert!(scope.admitted.load(Ordering::Acquire));
    assert!(
        scope
            .session
            .lock()
            .await
            .settings
            .lock()
            .unwrap()
            .dispatched
    );
    while let Some(Ok(raw)) = events.recv().now_or_never() {
        let event: Value = serde_json::from_str(&raw).unwrap();
        assert_ne!(
            event["client_request_id"], REQUEST_ID,
            "auxiliary count must not reject Send"
        );
    }
    assert!(
        listener.accept().now_or_never().is_none(),
        "stale count did not reach loopback"
    );
    assert!(alternate.accept().now_or_never().is_none());
}
