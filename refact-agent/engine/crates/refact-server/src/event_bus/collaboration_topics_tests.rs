use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, Request, StatusCode};
use hyper::body::HttpBody;
use refact_runtime_api::event_bus::{
    ControlEnvelope, ControlRecord, ControlRequest, DataEnvelope, DataType, ErrorCode, Interest,
    Scope, Topic, TopicKey, WireRecord,
};
use serde_json::{json, Value};
use tokio::sync::broadcast;
use tokio::sync::Mutex as AMutex;
use tokio_util::task::AbortOnDropHandle;
use tower::ServiceExt;

use super::{lane_key, run};
use crate::app_state::AppState;
use crate::chat::collaboration::Change;
use crate::chat::types::ChatSession;
use crate::event_bus::hub::{Connection, Partition, Principal};

const PRIVATE_ACCOUNT: &str = "acct-private-recipient";

fn change(chat: &str, revision: u64, presence: bool) -> Change {
    Change {
        chat_id: chat.into(),
        revision,
        inbox_accounts: vec![PRIVATE_ACCOUNT.into()],
        presence,
    }
}

struct Fixture {
    app: AppState,
    root: PathBuf,
    _dir: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
        Self {
            app: AppState::from_gcx(gcx).await,
            root,
            _dir: dir,
        }
    }

    async fn chat(&self, id: &str, root: Option<PathBuf>) -> Arc<AMutex<ChatSession>> {
        let mut session = ChatSession::new(id.to_owned());
        session.work_project_root = root;
        session.add_message(refact_chat_api::ChatMessage::new(
            "user".into(),
            format!("Private content of {id}"),
        ));
        let shared = Arc::new(AMutex::new(session));
        self.app
            .chat
            .sessions
            .write()
            .await
            .insert(id.to_owned(), shared.clone());
        shared
    }

    /// Runs the producer against a test change stream, counting store subscriptions.
    fn produce(
        &self,
        source: &broadcast::Sender<Change>,
    ) -> (AbortOnDropHandle<()>, Arc<AtomicUsize>) {
        let source = source.clone();
        self.produce_with(move || source.subscribe())
    }

    /// The store hands out `first` once; every later subscription is already closed.
    fn produce_once(
        &self,
        first: broadcast::Receiver<Change>,
    ) -> (AbortOnDropHandle<()>, Arc<AtomicUsize>) {
        let first = std::sync::Mutex::new(Some(first));
        self.produce_with(move || {
            first
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| broadcast::channel::<Change>(1).1)
        })
    }

    fn produce_with(
        &self,
        subscribe: impl Fn() -> broadcast::Receiver<Change> + Send + Sync + 'static,
    ) -> (AbortOnDropHandle<()>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let task = tokio::spawn(run(self.app.clone(), move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
            let receiver = subscribe();
            async move { receiver }
        }));
        (AbortOnDropHandle::new(task), calls)
    }

    async fn watch(&self, name: &str, chats: &[&str]) -> Connection {
        let hub = &self.app.gcx.event_bus;
        let principal = Principal::new(name.into());
        let mut conn = hub
            .open(principal.clone(), crate::event_bus::identity(&self.app.gcx))
            .unwrap();
        let Some(WireRecord::Control(ControlEnvelope {
            record: ControlRecord::Hello(hello),
            ..
        })) = conn.next().await
        else {
            panic!("hello first");
        };
        let replace = chats
            .iter()
            .map(|chat| {
                let key = lane_key(&self.app, chat);
                Interest {
                    topic: key.topic,
                    scope: key.scope,
                    cursor: None,
                    credits: None,
                }
            })
            .collect();
        hub.commit_with_fresh_snapshots(
            &principal,
            ControlRequest {
                connection_id: hello.connection_id,
                request_id: 1,
                replace: Some(replace),
                reset: None,
            },
            |_| Ok(Partition::Project),
            |_| true,
        )
        .unwrap();
        conn
    }
}

async fn record(conn: &mut Connection) -> WireRecord {
    loop {
        let record = tokio::time::timeout(Duration::from_secs(10), conn.next())
            .await
            .expect("an event bus record in time")
            .expect("open connection");
        if !matches!(
            record,
            WireRecord::Control(ControlEnvelope {
                record: ControlRecord::Heartbeat(_) | ControlRecord::SubscriptionAck(_),
                ..
            })
        ) {
            return record;
        }
    }
}

async fn data(conn: &mut Connection) -> DataEnvelope {
    match record(conn).await {
        WireRecord::Data(data) => data,
        other => panic!("data expected, got {other:?}"),
    }
}

fn chat_of(data: &DataEnvelope) -> &str {
    match &data.scope {
        Scope::Project {
            chat_id: Some(chat),
            ..
        } => chat,
        _ => panic!("chat-scoped lane expected"),
    }
}

#[tokio::test]
async fn watched_chat_gets_revision_and_presence_cuts_without_private_fields() {
    let f = Fixture::new().await;
    let (source, _) = broadcast::channel(16);
    let (_producer, _) = f.produce(&source);
    let mut conn = f.watch("viewer", &["chat-a"]).await;
    let first = data(&mut conn).await;
    assert_eq!(
        (
            first.topic,
            first.data_type,
            chat_of(&first),
            first.payload.clone()
        ),
        (
            Topic::ChatCollaboration,
            DataType::Snapshot,
            "chat-a",
            json!({"revision": null, "presence": 0})
        )
    );

    source.send(change("chat-b", 9, false)).unwrap();
    source.send(change("chat-a", 3, false)).unwrap();
    let revised = data(&mut conn).await;
    assert_eq!(revised.payload, json!({"revision": 3, "presence": 0}));
    let wire = serde_json::to_string(&WireRecord::Data(revised.clone())).unwrap();
    assert!(!wire.contains(PRIVATE_ACCOUNT), "{wire}");
    assert!(
        f.app
            .gcx
            .event_bus
            .cursor(&Partition::Project, &lane_key(&f.app, "chat-b"))
            .is_none(),
        "an unwatched chat never gets a lane"
    );

    source.send(change("chat-a", 3, true)).unwrap();
    let presence = data(&mut conn).await;
    assert_eq!(presence.payload, json!({"revision": 3, "presence": 1}));
    assert_eq!(presence.epoch, revised.epoch);

    // A repeated revision without presence is not a new cut.
    source.send(change("chat-a", 3, false)).unwrap();
    source.send(change("chat-a", 4, false)).unwrap();
    let next = data(&mut conn).await;
    assert_eq!(next.payload, json!({"revision": 4, "presence": 1}));
    assert_eq!(next.seq.0, presence.seq.0 + 1);
}

#[tokio::test]
async fn lagged_store_recuts_every_lane_in_a_new_epoch() {
    let f = Fixture::new().await;
    let (source, _) = broadcast::channel(2);
    let (_producer, _) = f.produce(&source);
    let mut conn = f.watch("viewer", &["chat-a"]).await;
    let first = data(&mut conn).await;
    for revision in 1..=5 {
        source.send(change("other", revision, false)).unwrap();
    }
    source.send(change("chat-a", 6, false)).unwrap();
    let gap = data(&mut conn).await;
    assert_eq!(gap.data_type, DataType::Gap);
    let fresh = data(&mut conn).await;
    assert_eq!(fresh.data_type, DataType::Snapshot);
    assert_ne!(fresh.epoch, first.epoch, "a lag never resumes the old cut");
    assert_eq!(fresh.payload, json!({"revision": 6, "presence": 0}));
}

#[tokio::test]
async fn unwatched_lanes_are_forgotten_and_a_new_interest_starts_a_new_epoch() {
    let f = Fixture::new().await;
    let (source, _) = broadcast::channel(16);
    let (_producer, _) = f.produce(&source);
    let mut conn = f.watch("viewer", &["chat-a"]).await;
    let first = data(&mut conn).await;
    drop(conn);
    let key = lane_key(&f.app, "chat-a");
    tokio::time::timeout(Duration::from_secs(5), async {
        while f
            .app
            .gcx
            .event_bus
            .cursor(&Partition::Project, &key)
            .is_some()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the producer forgets an unwatched lane");
    let mut again = f.watch("returning", &["chat-a"]).await;
    let next = data(&mut again).await;
    assert_eq!(next.data_type, DataType::Snapshot);
    assert_ne!(next.epoch, first.epoch);
}

#[tokio::test]
async fn closed_store_marks_lanes_unavailable_and_retries_with_backoff() {
    let f = Fixture::new().await;
    let (source, first) = broadcast::channel(16);
    let (_producer, calls) = f.produce_once(first);
    let mut conn = f.watch("viewer", &["chat-a"]).await;
    assert_eq!(data(&mut conn).await.data_type, DataType::Snapshot);
    tokio::time::pause();
    drop(source);
    assert_eq!(data(&mut conn).await.data_type, DataType::Gap);
    assert_eq!(data(&mut conn).await.data_type, DataType::Unavailable);
    tokio::time::sleep(Duration::from_secs(10)).await;
    // 1 + retries after 1s, 2s and 4s: a closed source is retried but never spins.
    let attempts = calls.load(Ordering::SeqCst);
    assert!((2..=5).contains(&attempts), "{attempts} subscriptions");
}

#[tokio::test]
async fn project_switch_revokes_lanes_of_chats_outside_the_new_project() {
    let f = Fixture::new().await;
    let other = f.root.parent().unwrap().join("other");
    std::fs::create_dir(&other).unwrap();
    let other = dunce::canonicalize(other).unwrap();
    f.chat("stays", Some(other.clone())).await;
    f.chat("leaves", Some(f.root.clone())).await;
    let (source, _) = broadcast::channel(16);
    let (_producer, calls) = f.produce(&source);
    let mut stays = f.watch("a", &["stays"]).await;
    let mut leaves = f.watch("b", &["leaves"]).await;
    let before = data(&mut stays).await;
    data(&mut leaves).await;

    *f.app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![other];
    f.app.chat.workspace_changed_tx.send(()).unwrap();
    let WireRecord::Control(ControlEnvelope {
        record: ControlRecord::TopicError(error),
        ..
    }) = record(&mut leaves).await
    else {
        panic!("the lane of a chat outside the new project is revoked");
    };
    assert_eq!(error.code, ErrorCode::Revoked);
    assert_eq!(data(&mut stays).await.data_type, DataType::Gap);
    let fresh = data(&mut stays).await;
    assert_eq!(fresh.data_type, DataType::Snapshot);
    assert_ne!(fresh.epoch, before.epoch);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "rebound to the new project's store"
    );
}

/// A signed-in project member through the real HTTP bus routes.
struct Member {
    fixture: Fixture,
    router: axum::Router,
    _accounts: refact_auth_core::AccountStore,
    grants: crate::event_bus_core::grant_store::GrantStore,
    member: refact_runtime_api::caller::AccountId,
    token: String,
}

impl Member {
    async fn new() -> Self {
        use crate::event_bus_core::grant_store::GrantStore;
        use crate::event_bus_core::project_access::ProjectAccess;
        use refact_auth_core::{AccountStore, InviteAccess, InviteExpiry, InviteRole, ProjectId};
        let fixture = Fixture::new().await;
        let app = fixture.app.clone();
        let router = crate::http::routers::v1::make_v1_router(app.clone()).with_state(app.clone());
        let accounts = AccountStore::new(app.gcx.config_dir.join("multiuser.json")).unwrap();
        let grants = GrantStore::new(&fixture.root).unwrap();
        let (accounts, grants, token, member) = tokio::task::spawn_blocking(move || {
            accounts
                .bootstrap_first_admin_session("Alice", "temporary password")
                .unwrap();
            let now = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
            let project = ProjectId::parse("test-project").unwrap();
            let role = InviteRole::User(InviteAccess::Selected {
                keys: Default::default(),
            });
            let invite = accounts
                .issue_invite(&project, role, 1, InviteExpiry::OneDay, now)
                .unwrap();
            let accepted = ProjectAccess::new(&accounts, &project, &grants)
                .accept_invite(invite.code().as_str(), "Bob", "member password", now)
                .unwrap();
            let session = accepted.session();
            let member =
                refact_runtime_api::caller::AccountId::new(session.account().id().as_str())
                    .unwrap();
            let token = session.token().as_str().to_owned();
            (accounts, grants, token, member)
        })
        .await
        .unwrap();
        Self {
            fixture,
            router,
            _accounts: accounts,
            grants,
            member,
            token,
        }
    }

    fn grant(&self, keys: &[&str]) {
        let keys = keys.iter().map(|key| key.parse().unwrap()).collect();
        self.grants
            .replace(
                &self.member,
                Some(refact_runtime_api::resource_access::Grant::Selected {
                    keys,
                }),
            )
            .unwrap();
    }

    fn request(&self, token: Option<&str>) -> axum::http::request::Builder {
        let builder = Request::builder()
            .extension(ConnectInfo(SocketAddr::from(([192, 0, 2, 45], 4010))))
            .header(header::HOST, "workspace.test")
            .header(header::ORIGIN, "http://workspace.test");
        match token {
            Some(token) => builder.header(header::COOKIE, format!("refact_session={token}")),
            None => builder,
        }
    }

    async fn stream(&self) -> (Feed, String) {
        let response = self
            .router
            .clone()
            .oneshot(
                self.request(Some(&self.token))
                    .uri("/event-bus")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut feed = Feed {
            body: response.into_body(),
            buffer: Vec::new(),
        };
        let WireRecord::Control(ControlEnvelope {
            record: ControlRecord::Hello(hello),
            ..
        }) = feed.record().await
        else {
            panic!("hello first");
        };
        (feed, hello.connection_id)
    }

    async fn control(&self, id: &str, request_id: u64, keys: &[TopicKey]) -> StatusCode {
        let body = json!({"connection_id": id, "request_id": request_id, "replace": keys});
        self.router
            .clone()
            .oneshot(
                self.request(Some(&self.token))
                    .method("POST")
                    .uri("/event-bus/control")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    }
}

impl Drop for Member {
    fn drop(&mut self) {
        self.fixture.app.gcx.event_bus.close();
    }
}

struct Feed {
    body: axum::body::BoxBody,
    buffer: Vec<u8>,
}

impl Feed {
    async fn record(&mut self) -> WireRecord {
        loop {
            if let Some(end) = self.buffer.windows(2).position(|w| w == b"\n\n") {
                let frame: Vec<u8> = self.buffer.drain(..end + 2).collect();
                let text = std::str::from_utf8(&frame).unwrap();
                let line = text
                    .lines()
                    .find_map(|line| line.strip_prefix("data:"))
                    .unwrap();
                let record: WireRecord = serde_json::from_str(line.trim_start()).unwrap();
                if matches!(
                    record,
                    WireRecord::Control(ControlEnvelope {
                        record: ControlRecord::Heartbeat(_) | ControlRecord::SubscriptionAck(_),
                        ..
                    })
                ) {
                    continue;
                }
                return record;
            }
            let chunk = tokio::time::timeout(Duration::from_secs(10), self.body.data())
                .await
                .expect("an event bus frame in time")
                .expect("open event bus")
                .unwrap();
            self.buffer.extend_from_slice(&chunk);
        }
    }
}

#[tokio::test]
async fn members_need_chat_access_and_lose_the_lane_when_it_is_revoked() {
    let m = Member::new().await;
    let app = m.fixture.app.clone();
    m.fixture.chat("shared", Some(m.fixture.root.clone())).await;
    let (source, _) = broadcast::channel(16);
    let (_producer, _) = m.fixture.produce(&source);
    let key = lane_key(&app, "shared");

    // Public and anonymous callers never open the bus.
    let anonymous = m
        .router
        .clone()
        .oneshot(
            m.request(None)
                .uri("/event-bus")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_ne!(anonymous.status(), StatusCode::OK);

    let (mut feed, id) = m.stream().await;
    assert_eq!(
        m.control(&id, 1, std::slice::from_ref(&key)).await,
        StatusCode::FORBIDDEN
    );
    let WireRecord::Control(ControlEnvelope {
        record: ControlRecord::TopicError(denied),
        ..
    }) = feed.record().await
    else {
        panic!("a member without chat access is refused");
    };
    assert_eq!(
        (denied.topic, denied.code, denied.scope.clone()),
        (
            Topic::ChatCollaboration,
            ErrorCode::Unauthorized,
            key.scope.clone()
        )
    );

    m.grant(&["chat:shared"]);
    assert_eq!(
        m.control(&id, 2, std::slice::from_ref(&key)).await,
        StatusCode::OK
    );
    let WireRecord::Data(first) = feed.record().await else {
        panic!("the granted lane starts with a cut");
    };
    assert_eq!(
        (first.topic, first.data_type),
        (Topic::ChatCollaboration, DataType::Snapshot)
    );
    source.send(change("shared", 2, false)).unwrap();
    let WireRecord::Data(changed) = feed.record().await else {
        panic!("an invalidation follows a store change");
    };
    assert_eq!(changed.payload, json!({"revision": 2, "presence": 0}));
    let wire: Value = serde_json::to_value(WireRecord::Data(changed)).unwrap();
    assert!(!wire.to_string().contains(PRIVATE_ACCOUNT));

    m.grant(&[]);
    let revoked = loop {
        match feed.record().await {
            WireRecord::Control(ControlEnvelope {
                record: ControlRecord::TopicError(error),
                ..
            }) => break error,
            WireRecord::Data(data) if data.topic == Topic::ChatCollaboration => {
                panic!("no cut after the grant is withdrawn: {:?}", data.payload)
            }
            _ => {}
        }
    };
    assert_eq!(
        (revoked.code, revoked.scope),
        (ErrorCode::Revoked, key.scope)
    );
    assert!(
        app.gcx.event_bus.current_keys(&id).is_empty(),
        "the revoked lane is no longer subscribed"
    );
}
