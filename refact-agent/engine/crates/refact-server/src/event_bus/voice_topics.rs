use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;

use refact_runtime_api::event_bus::voice_payloads::{
    VoiceStatusPayload, VoiceTranscriptPayload, VoiceTranscriptState,
};
use refact_runtime_api::event_bus::{ErrorCode, GapReason, Scope, Topic, TopicKey};
use serde::Serialize;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::app_state::AppState;
use crate::global_context::GlobalContext;
use crate::voice::{TranscriptProjection, TranscriptState, VoiceStatusResponse};

use super::device::{scope_id, track};
use super::hub::{Hub, Partition};
use super::project_key;

pub(crate) fn validate(key: &TopicKey) -> Result<(), ErrorCode> {
    let Scope::Project {
        chat_id: None,
        resource_id,
        variant: None,
        ..
    } = &key.scope
    else {
        return Err(ErrorCode::InvalidScope);
    };
    match key.topic {
        Topic::VoiceStatus if resource_id.is_none() => Ok(()),
        Topic::VoiceTranscript if resource_id.as_deref().is_some_and(scope_id) => Ok(()),
        _ => Err(ErrorCode::InvalidScope),
    }
}

pub(crate) fn retained(app: &AppState, session_id: &str) -> bool {
    app.gcx
        .event_bus
        .cursor(&Partition::Project, &transcript_key(&app.gcx, session_id))
        .is_some()
}

fn transcript_key(gcx: &GlobalContext, session_id: &str) -> TopicKey {
    TopicKey {
        topic: Topic::VoiceTranscript,
        scope: Scope::Project {
            project_id: super::project_id(gcx).into(),
            chat_id: None,
            resource_id: Some(session_id.into()),
            variant: None,
        },
    }
}

pub(crate) async fn admit(app: &AppState, key: &TopicKey) -> Result<(), ErrorCode> {
    match (key.topic, &key.scope) {
        (Topic::VoiceStatus, _) => Ok(()),
        (
            Topic::VoiceTranscript,
            Scope::Project {
                resource_id: Some(session_id),
                ..
            },
        ) => {
            if app.chat.voice_service.has_session(session_id).await || retained(app, session_id) {
                Ok(())
            } else {
                Err(ErrorCode::NotFound)
            }
        }
        _ => Err(ErrorCode::UnsupportedTopic),
    }
}

pub(crate) fn start(app: &AppState) {
    track(tokio::spawn(supervise(app.clone())));
}

#[derive(Default)]
struct Forwarders(BTreeMap<TopicKey, Option<JoinHandle<()>>>);

impl Drop for Forwarders {
    fn drop(&mut self) {
        for task in std::mem::take(&mut self.0).into_values().flatten() {
            task.abort();
        }
    }
}

async fn supervise(app: AppState) {
    let hub = &app.gcx.event_bus;
    let service = app.chat.voice_service.clone();
    let mut status = service.subscribe_status();
    let mut interests = hub.interest_changes();
    let status_key = project_key(&app.gcx, Topic::VoiceStatus);
    let mut forwarders = Forwarders::default();
    let mut status_dirty = true;
    while !app.gcx.shutdown_flag.load(Ordering::Acquire) {
        if status_dirty {
            status.borrow_and_update();
            publish_status(hub, &status_key, &service.status().await);
            status_dirty = false;
        }
        reconcile(&app, &mut forwarders).await;
        tokio::select! {
            changed = status.changed() => {
                if changed.is_err() {
                    return;
                }
                status_dirty = true;
            }
            changed = interests.changed() => if changed.is_err() {
                return;
            },
        }
    }
}

async fn reconcile(app: &AppState, forwarders: &mut Forwarders) {
    let hub = &app.gcx.event_bus;
    let desired: BTreeSet<TopicKey> = hub
        .interests()
        .into_iter()
        .filter(|(partition, key)| {
            *partition == Partition::Project && key.topic == Topic::VoiceTranscript
        })
        .map(|(_, key)| key)
        .collect();
    let dropped: Vec<TopicKey> = forwarders
        .0
        .keys()
        .filter(|key| !desired.contains(*key))
        .cloned()
        .collect();
    for key in dropped {
        if let Some(Some(task)) = forwarders.0.remove(&key) {
            task.abort();
            let _ = task.await;
        }
        hub.forget(Partition::Project, &key);
    }
    for key in desired {
        if !forwarders.0.contains_key(&key) {
            let task = start_forwarder(app, &key).await;
            forwarders.0.insert(key, task);
        }
    }
}

async fn start_forwarder(app: &AppState, key: &TopicKey) -> Option<JoinHandle<()>> {
    let Scope::Project {
        resource_id: Some(session_id),
        ..
    } = &key.scope
    else {
        return None;
    };
    match app.chat.voice_service.session_projection(session_id).await {
        Some(projection) => Some(tokio::spawn(forward(
            app.clone(),
            key.clone(),
            session_id.clone(),
            projection,
        ))),
        None => {
            app.gcx.event_bus.topic_error(key, ErrorCode::NotFound);
            None
        }
    }
}

async fn forward(
    app: AppState,
    key: TopicKey,
    session_id: String,
    mut projection: watch::Receiver<TranscriptProjection>,
) {
    let hub = &app.gcx.event_bus;
    let mut interests = hub.interest_changes();
    let mut live = true;
    let mut dirty = true;
    while !app.gcx.shutdown_flag.load(Ordering::Acquire) {
        if dirty || hub.needs_checkpoint(&Partition::Project, &key) {
            let payload = transcript_payload(&session_id, &projection.borrow_and_update());
            publish(hub, &key, &payload);
            dirty = false;
        }
        tokio::select! {
            changed = projection.changed(), if live => {
                if changed.is_ok() {
                    dirty = true;
                } else {
                    live = false;
                }
            }
            changed = interests.changed() => if changed.is_err() {
                return;
            },
        }
    }
}

fn publish(hub: &Hub, key: &TopicKey, payload: &impl Serialize) {
    if hub
        .replace(Partition::Project, key.clone(), payload)
        .is_err()
    {
        hub.invalidate(Partition::Project, key.clone(), GapReason::SourceLag);
        hub.finish_remote_checkpoint(&Partition::Project, key);
    }
}

fn publish_status(hub: &Hub, key: &TopicKey, status: &VoiceStatusResponse) {
    publish(
        hub,
        key,
        &VoiceStatusPayload {
            enabled: status.enabled,
            model_loaded: status.model_loaded,
            model_name: status.model_name.clone(),
            is_downloading: status.is_downloading,
            download_progress: status.download_progress,
        },
    );
}

fn transcript_payload(
    session_id: &str,
    projection: &TranscriptProjection,
) -> VoiceTranscriptPayload {
    VoiceTranscriptPayload {
        session_id: session_id.to_owned(),
        state: match projection.state {
            TranscriptState::Active => VoiceTranscriptState::Active,
            TranscriptState::Ended => VoiceTranscriptState::Ended,
            TranscriptState::Error => VoiceTranscriptState::Error,
        },
        text: projection.text.clone(),
        is_final: projection.is_final,
        duration_ms: projection.duration_ms,
        error: projection.error.clone(),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use axum::Router;
    use refact_runtime_api::event_bus::{
        ControlEnvelope, ControlRecord, DataEnvelope, DataType, WireRecord,
    };
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use super::*;
    use crate::event_bus::hub::{Connection, Principal};
    use crate::voice::{SharedVoiceService, VoiceService};

    const TOKEN: &str = "worker-test-token";
    const WAIT: Duration = Duration::from_secs(10);

    struct Env {
        app: AppState,
        router: Router,
        _dir: tempfile::TempDir,
    }

    struct Client {
        conn: Connection,
        id: String,
        request: u64,
    }

    impl Env {
        async fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
                dir.path().join("cache"),
                dir.path().join("config"),
            )
            .await;
            std::sync::Arc::get_mut(&mut gcx)
                .unwrap()
                .cmdline
                .daemon_auth_token = Some(TOKEN.into());
            let app = AppState::from_gcx(gcx).await;
            let router =
                crate::http::routers::v1::make_v1_router(app.clone()).with_state(app.clone());
            start(&app);
            let env = Self {
                app,
                router,
                _dir: dir,
            };
            let status_key = env.hub_key(Topic::VoiceStatus, None);
            eventually(|| async { env.cursor_exists(&status_key) }).await;
            env
        }

        fn service(&self) -> &SharedVoiceService {
            &self.app.chat.voice_service
        }

        fn wire_key(&self, topic: &str, session: Option<&str>) -> Value {
            let mut scope = json!({
                "kind": "project",
                "project_id": crate::event_bus::project_id(&self.app.gcx),
            });
            if let Some(session) = session {
                scope["resource_id"] = json!(session);
            }
            json!({"topic": topic, "scope": scope})
        }

        fn hub_key(&self, topic: Topic, session: Option<&str>) -> TopicKey {
            TopicKey {
                topic,
                scope: Scope::Project {
                    project_id: crate::event_bus::project_id(&self.app.gcx).into(),
                    chat_id: None,
                    resource_id: session.map(str::to_owned),
                    variant: None,
                },
            }
        }

        fn cursor_exists(&self, key: &TopicKey) -> bool {
            self.app
                .gcx
                .event_bus
                .cursor(&Partition::Project, key)
                .is_some()
        }

        async fn send(&self, request: Request<Body>) -> (StatusCode, Value) {
            let response = self.router.clone().oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
            (
                status,
                serde_json::from_slice(&bytes).unwrap_or(Value::Null),
            )
        }

        async fn post(&self, uri: &str, body: Value) -> (StatusCode, Value) {
            self.send(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
        }

        async fn client(&self) -> Client {
            let mut conn = self
                .app
                .gcx
                .event_bus
                .open(
                    Principal::new("engine-operator".into()),
                    crate::event_bus::identity(&self.app.gcx),
                )
                .unwrap();
            let WireRecord::Control(ControlEnvelope {
                record: ControlRecord::Hello(hello),
                ..
            }) = conn.next().await.unwrap()
            else {
                panic!("hello first");
            };
            Client {
                conn,
                id: hello.connection_id,
                request: 0,
            }
        }
    }

    impl Client {
        async fn subscribe(&mut self, env: &Env, keys: Vec<Value>) -> StatusCode {
            self.request += 1;
            let body = json!({
                "connection_id": self.id,
                "request_id": self.request,
                "replace": keys,
            });
            env.send(
                Request::builder()
                    .method("POST")
                    .uri("/event-bus/control")
                    .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .0
        }

        async fn record(&mut self) -> WireRecord {
            tokio::time::timeout(WAIT, self.conn.next())
                .await
                .expect("event bus record")
                .expect("open connection")
        }

        async fn data(&mut self) -> DataEnvelope {
            loop {
                match self.record().await {
                    WireRecord::Data(data) => return data,
                    WireRecord::Control(ControlEnvelope {
                        record: ControlRecord::SubscriptionAck(_) | ControlRecord::Heartbeat(_),
                        ..
                    }) => {}
                    WireRecord::Control(other) => panic!("unexpected control record {other:?}"),
                }
            }
        }

        async fn data_until(&mut self, predicate: impl Fn(&Value) -> bool) -> DataEnvelope {
            loop {
                let data = self.data().await;
                if predicate(&data.payload) {
                    return data;
                }
            }
        }
    }

    async fn eventually<F, Fut>(mut condition: F)
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        tokio::time::timeout(WAIT, async {
            while !condition().await {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("condition was not reached");
    }

    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn status_is_a_snapshot_then_follows_every_status_revision_change() {
        let env = Env::new().await;
        let mut client = env.client().await;
        assert_eq!(
            client
                .subscribe(&env, vec![env.wire_key("voice.status", None)])
                .await,
            StatusCode::OK
        );
        let first = client.data().await;
        assert_eq!(
            (first.topic, first.data_type),
            (Topic::VoiceStatus, DataType::Snapshot)
        );
        assert_eq!(
            first.payload,
            json!({
                "enabled": VoiceService::is_enabled(),
                "model_loaded": false,
                "model_name": "base.en",
                "is_downloading": false,
                "download_progress": 0,
            })
        );

        let service = env.service();
        assert!(service.begin_download());
        service.report_download_progress(37);
        let downloading = client
            .data_until(|payload| payload["download_progress"] == 37)
            .await;
        assert_eq!(downloading.payload["is_downloading"], true);
        assert!(downloading.seq > first.seq);

        service.finish_download();
        let finished = client
            .data_until(|payload| payload["is_downloading"] == false)
            .await;
        assert_eq!(finished.payload["download_progress"], 37);
        assert!(finished.seq > downloading.seq);
    }

    #[tokio::test]
    async fn transcript_is_command_created_replayed_final_and_forgotten_when_interest_drops() {
        let env = Env::new().await;
        let id = "session-1";
        let key = env.hub_key(Topic::VoiceTranscript, Some(id));
        let (status, _) = env
            .post("/voice/stream/session-1/start", json!({"language": "en"}))
            .await;
        assert_eq!(status, StatusCode::OK);
        let session = env.service().session(id).await.unwrap();
        session
            .lock()
            .await
            .publish_transcript("hello".into(), false, 1000);

        let mut first = env.client().await;
        assert_eq!(
            first
                .subscribe(&env, vec![env.wire_key("voice.transcript", Some(id))])
                .await,
            StatusCode::OK
        );
        let snapshot = first.data().await;
        assert_eq!(
            (snapshot.topic, snapshot.data_type),
            (Topic::VoiceTranscript, DataType::Snapshot)
        );
        assert_eq!(
            snapshot.payload,
            json!({
                "session_id": id,
                "state": "active",
                "text": "hello",
                "is_final": false,
                "duration_ms": 1000,
                "error": null,
            })
        );

        session
            .lock()
            .await
            .publish_transcript("hello world".into(), false, 2000);
        drop(session);
        let live = first
            .data_until(|payload| payload["text"] == "hello world")
            .await;
        assert_eq!(live.payload["state"], "active");
        assert!(live.seq > snapshot.seq);

        let (status, _) = env
            .post(
                "/voice/stream/session-1/chunk",
                json!({"audio_data": "", "is_final": true}),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        let ended = first
            .data_until(|payload| payload["state"] == "ended")
            .await;
        assert_eq!(
            ended.payload,
            json!({
                "session_id": id,
                "state": "ended",
                "text": "",
                "is_final": true,
                "duration_ms": 0,
                "error": null,
            })
        );
        eventually(|| async { !env.service().has_session(id).await }).await;
        assert!(env.cursor_exists(&key));
        let (status, _) = env.post("/voice/stream/session-1/start", json!({})).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(!env.service().has_session(id).await);

        let mut second = env.client().await;
        assert_eq!(
            second
                .subscribe(&env, vec![env.wire_key("voice.transcript", Some(id))])
                .await,
            StatusCode::OK
        );
        let retained = second.data().await;
        assert_eq!(retained.payload["state"], "ended");

        assert_eq!(first.subscribe(&env, vec![]).await, StatusCode::OK);
        settle().await;
        assert!(env.cursor_exists(&key));
        assert_eq!(second.subscribe(&env, vec![]).await, StatusCode::OK);
        eventually(|| async { !env.cursor_exists(&key) }).await;
        assert!(env.app.gcx.event_bus.interests().is_empty());

        assert_eq!(
            first
                .subscribe(&env, vec![env.wire_key("voice.transcript", Some(id))])
                .await,
            StatusCode::NOT_FOUND
        );
        assert!(!env.service().has_session(id).await);
        let (status, _) = env.post("/voice/stream/session-1/start", json!({})).await;
        assert_eq!(status, StatusCode::OK);
        assert!(env.service().has_session(id).await);
    }

    #[cfg(not(feature = "voice"))]
    #[tokio::test]
    async fn a_failed_final_transcription_is_published_as_a_terminal_error() {
        use base64::Engine;

        let env = Env::new().await;
        let id = "session-error";
        env.post("/voice/stream/session-error/start", json!({}))
            .await;
        let mut client = env.client().await;
        assert_eq!(
            client
                .subscribe(&env, vec![env.wire_key("voice.transcript", Some(id))])
                .await,
            StatusCode::OK
        );
        assert_eq!(client.data().await.payload["state"], "active");

        let samples = base64::engine::general_purpose::STANDARD.encode([0u8, 1, 2, 3]);
        let (status, _) = env
            .post(
                "/voice/stream/session-error/chunk",
                json!({"audio_data": samples, "is_final": true}),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        let failed = client
            .data_until(|payload| payload["state"] == "error")
            .await;
        assert_eq!(
            failed.payload,
            json!({
                "session_id": id,
                "state": "error",
                "text": "",
                "is_final": false,
                "duration_ms": 0,
                "error": "Voice feature not enabled",
            })
        );
        eventually(|| async { !env.service().has_session(id).await }).await;
    }

    #[tokio::test]
    async fn subscribing_to_an_unknown_session_is_rejected_and_creates_nothing() {
        let env = Env::new().await;
        let mut client = env.client().await;
        assert_eq!(
            client
                .subscribe(
                    &env,
                    vec![env.wire_key("voice.transcript", Some("never-started"))]
                )
                .await,
            StatusCode::NOT_FOUND
        );
        let WireRecord::Control(ControlEnvelope {
            record: ControlRecord::TopicError(error),
            ..
        }) = client.record().await
        else {
            panic!("typed topic error");
        };
        assert_eq!(
            (error.topic, error.code),
            (Topic::VoiceTranscript, ErrorCode::NotFound)
        );
        settle().await;
        assert!(!env.service().has_session("never-started").await);
        assert!(env.app.gcx.event_bus.interests().is_empty());
        assert!(!env.cursor_exists(&env.hub_key(Topic::VoiceTranscript, Some("never-started"))));

        assert_eq!(
            client
                .subscribe(
                    &env,
                    vec![env.wire_key("voice.transcript", Some("not a valid id"))]
                )
                .await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            client
                .subscribe(&env, vec![env.wire_key("voice.status", Some("session"))])
                .await,
            StatusCode::BAD_REQUEST
        );
        assert!(!env.service().has_session("not a valid id").await);
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_subscription_causes_no_recurring_work() {
        let env = Env::new().await;
        let id = "session-idle";
        env.post("/voice/stream/session-idle/start", json!({}))
            .await;
        let mut client = env.client().await;
        assert_eq!(
            client
                .subscribe(
                    &env,
                    vec![
                        env.wire_key("voice.status", None),
                        env.wire_key("voice.transcript", Some(id)),
                    ],
                )
                .await,
            StatusCode::OK
        );
        let first = client.data().await;
        let second = client.data().await;
        let mut topics = [first.topic, second.topic];
        topics.sort();
        assert_eq!(topics, [Topic::VoiceStatus, Topic::VoiceTranscript]);

        let status_key = env.hub_key(Topic::VoiceStatus, None);
        let transcript_key = env.hub_key(Topic::VoiceTranscript, Some(id));
        let hub = &env.app.gcx.event_bus;
        let before = (
            hub.cursor(&Partition::Project, &status_key),
            hub.cursor(&Partition::Project, &transcript_key),
        );
        let revisions = env.service().subscribe_status();

        tokio::time::advance(Duration::from_secs(600)).await;
        settle().await;

        loop {
            match tokio::time::timeout(Duration::ZERO, client.conn.next()).await {
                Err(_) => break,
                Ok(Some(WireRecord::Control(ControlEnvelope {
                    record: ControlRecord::Heartbeat(_),
                    ..
                }))) => {}
                Ok(other) => panic!("an idle subscription produced {other:?}"),
            }
        }
        assert_eq!(
            (
                hub.cursor(&Partition::Project, &status_key),
                hub.cursor(&Partition::Project, &transcript_key),
            ),
            before
        );
        assert!(!revisions.has_changed().unwrap());

        assert!(env.service().begin_download());
        let moved = client
            .data_until(|payload| payload["is_downloading"] == true)
            .await;
        assert_eq!(moved.topic, Topic::VoiceStatus);
    }
}
