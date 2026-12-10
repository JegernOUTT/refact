use std::path::{Path, PathBuf};
use std::sync::{atomic::Ordering, Arc};
use std::time::Duration;

use refact_review_core::{Error, Review, ReviewStore};
use refact_runtime_api::event_bus::{ErrorCode, Scope, Topic, TopicKey};

use crate::event_bus_core::keyed::{self, ChangeSignal, Producer, Projection};
use crate::app_state::AppState;
use crate::global_context::GlobalContext;
use crate::review::{chat_bridge, http::slim, runs, service};

static CHANGED: ChangeSignal = ChangeSignal::new();

pub(crate) fn validate(key: &TopicKey) -> Result<(), ErrorCode> {
    if !matches!(
        &key.scope,
        Scope::Project { chat_id: None, resource_id: Some(id), .. }
            if !id.is_empty() && id.len() <= 128
                && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    ) {
        return Err(ErrorCode::InvalidScope);
    }
    match (key.topic, keyed::variant(key)) {
        (Topic::ReviewStatus, None | Some("chat" | "stack")) | (Topic::ReviewDeliveries, None) => {
            Ok(())
        }
        (Topic::ReviewStatus | Topic::ReviewDeliveries, _) => Err(ErrorCode::InvalidScope),
        _ => Err(ErrorCode::UnsupportedTopic),
    }
}

pub(crate) fn start(gcx: &Arc<GlobalContext>) {
    ReviewStore::install_change_listener(|| CHANGED.bump());
    keyed::forward_watch(
        gcx,
        crate::event_bus_core::signals::work::CALLER_CHANGED.subscribe(),
        &CHANGED,
    );
    keyed::spawn_producer(
        gcx,
        Producer {
            owns: |key| validate(key).is_ok(),
            eager: |_| Vec::new(),
            coalesce: Duration::ZERO,
            changes: CHANGED.subscribe(),
            compute: Arc::new(|gcx, key| Box::pin(compute(gcx, key))),
        },
    );
    start_maintenance(gcx);
}

async fn visible_root(app: &AppState, id: &str, project_dirs: &[PathBuf]) -> Option<PathBuf> {
    let session = app.chat.sessions.read().await.get(id).cloned()?;
    let (source, worktree) = {
        let session = session.lock().await;
        if session.closed
            || !session
                .work_project_root
                .as_ref()
                .is_some_and(|root| project_dirs.contains(root))
        {
            return None;
        }
        (
            crate::coordination::scope::session_source_root(&session)?,
            session.thread.worktree.clone(),
        )
    };
    let root =
        crate::coordination::roots::resolve_source_workspace_root(app.gcx.clone(), source.to_str())
            .await
            .ok()?;
    if let Some(worktree) = worktree {
        let roots =
            crate::coordination::roots::load_project_roots(app.gcx.clone(), root.clone()).await;
        let registered = roots.get(&worktree.id)?.path.as_ref()?;
        if dunce::canonicalize(registered).ok()? != dunce::canonicalize(&worktree.root).ok()? {
            return None;
        }
    }
    Some(root)
}

fn store_exists(root: &Path) -> bool {
    root.join(".refact/reviews/reviews.sqlite").is_file()
}

async fn resolve_review(
    app: &AppState,
    roots: &[PathBuf],
    id: &str,
) -> Result<(PathBuf, Review), Projection> {
    if roots.len() > 64 {
        return Err(Projection::Unavailable);
    }
    let mut found = None;
    for root in roots {
        let Ok(root) = tokio::fs::canonicalize(root).await else {
            continue;
        };
        let root = dunce::simplified(&root).to_path_buf();
        if !store_exists(&root) {
            continue;
        }
        let id = id.to_owned();
        match service::with_store(root.clone(), move |store| store.load(&id)).await {
            Ok(review) => {
                if visible_root(app, &review.owner_chat_id, roots)
                    .await
                    .as_ref()
                    != Some(&root)
                {
                    return Err(Projection::Revoked);
                }
                if found.replace((root, review)).is_some() {
                    return Err(Projection::Revoked);
                }
            }
            Err(Error::NotFound) => {}
            Err(_) => return Err(Projection::Unavailable),
        }
    }
    found.ok_or(Projection::Unavailable)
}

async fn compute(gcx: Arc<GlobalContext>, key: TopicKey) -> Projection {
    let app = gcx.app_state(gcx.clone());
    let Some(id) = keyed::resource_id(&key) else {
        return Projection::Unavailable;
    };
    let roots = crate::files_correction::get_unscoped_project_dirs(gcx).await;
    let (root, owner, projection) = match (key.topic, keyed::variant(&key)) {
        (Topic::ReviewStatus, Some(variant @ ("chat" | "stack"))) => {
            let Some(root) = visible_root(&app, id, &roots).await else {
                return Projection::Revoked;
            };
            let owner = id.to_owned();
            let projection = if variant == "chat" {
                service::get_for_chat(root.clone(), owner.clone())
                    .await
                    .map(|review| Projection::of(&review.map(slim)))
            } else if store_exists(&root) {
                let owner = owner.clone();
                service::with_store(root.clone(), move |store| store.get_stack_for_chat(&owner))
                    .await
                    .map(|stack| Projection::of(&stack))
            } else {
                Ok(Projection::Snapshot(serde_json::Value::Null))
            };
            (root, owner, projection.unwrap_or(Projection::Unavailable))
        }
        (Topic::ReviewStatus | Topic::ReviewDeliveries, None) => {
            let (root, review) = match resolve_review(&app, &roots, id).await {
                Ok(found) => found,
                Err(result) => return result,
            };
            let owner = review.owner_chat_id.clone();
            let projection = if key.topic == Topic::ReviewDeliveries {
                let id = id.to_owned();
                service::with_store(root.clone(), move |store| store.pending_deliveries(&id))
                    .await
                    .map_or(Projection::Unavailable, |rows| Projection::of(&rows))
            } else {
                Projection::of(&slim(review))
            };
            (root, owner, projection)
        }
        _ => return Projection::Unavailable,
    };
    let roots = crate::files_correction::get_unscoped_project_dirs(app.gcx.clone()).await;
    if visible_root(&app, &owner, &roots).await.as_ref() != Some(&root) {
        return Projection::Revoked;
    }
    projection
}

async fn maintain(
    app: &AppState,
    only_chat: Option<String>,
    reconcile_runs: bool,
    recover_delivery: bool,
) {
    let roots = crate::files_correction::get_unscoped_project_dirs(app.gcx.clone()).await;
    let ids = match only_chat {
        Some(id) => vec![id],
        None => app.chat.sessions.read().await.keys().cloned().collect(),
    };
    for chat in ids {
        let Some(root) = visible_root(app, &chat, &roots).await else {
            continue;
        };
        if !store_exists(&root) {
            continue;
        }
        let Ok(reviews) =
            service::with_store(root.clone(), move |store| store.list_for_chat(&chat)).await
        else {
            continue;
        };
        for review in reviews {
            if reconcile_runs && review.runs.iter().any(|run| run.finished_at_ms.is_none()) {
                if let Err(error) = runs::refresh_runs(app, root.clone(), review.clone()).await {
                    tracing::warn!(%error, "review run reconciliation failed");
                }
            }
            if recover_delivery && !review.threads.is_empty() {
                if let Err(error) = chat_bridge::flush_read_only(app, root.clone(), &review).await {
                    tracing::warn!(%error, "review delivery pending");
                }
            }
        }
    }
}

fn start_maintenance(gcx: &Arc<GlobalContext>) {
    let app = gcx.app_state(gcx.clone());
    let weak = Arc::downgrade(gcx);
    let closed = gcx.client_state.cancellation();
    let mut agents = app.agents.subscribe_revisions();
    let mut trajectories = app.chat.trajectory_events_tx.subscribe();
    drop(app);
    keyed::spawn(gcx, async move {
        loop {
            let (chat, reconcile_runs, recover_delivery) = tokio::select! {
                _ = closed.cancelled() => return,
                revision = agents.changed() => match revision {
                    Ok(()) => (None, true, false),
                    Err(_) => return,
                },
                received = trajectories.recv() => match received {
                    Ok(event) if event.event_type != "deleted" => (Some(event.id), true, true),
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => (None, true, true),
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                },
            };
            let Some(gcx) = weak.upgrade() else {
                return;
            };
            if gcx.shutdown_flag.load(Ordering::Relaxed) {
                return;
            }
            let app = gcx.app_state(gcx.clone());
            tokio::select! {
                _ = closed.cancelled() => return,
                _ = maintain(&app, chat, reconcile_runs, recover_delivery) => {},
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        extract::ConnectInfo,
        http::{Request, StatusCode},
        Router,
    };
    use hyper::body::HttpBody;
    use refact_review_core::{
        Actor, ActorKind, Contribution, Mutation, Operation, Origin, Run, RunStatus, StackManifest,
        Thread,
    };
    use serde_json::{json, Value};
    use tower::ServiceExt;

    struct Fixture {
        app: AppState,
        router: Router,
        dir: tempfile::TempDir,
        root: PathBuf,
    }

    impl Fixture {
        async fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            // Canonical like every project root in production: the workspace folders resolve
            // through `canonicalize`, and a chat's root must equal one of them to be visible. A
            // temp dir under a symlink (macOS's `/var` -> `/private/var`) would not.
            let root = dunce::canonicalize(dir.path()).unwrap().join("project");
            std::fs::create_dir(&root).unwrap();
            let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
                dir.path().join("cache"),
                dir.path().join("config"),
            )
            .await;
            *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
            let app = gcx.app_state(gcx.clone());
            start(&gcx);
            let router =
                refact_lsp::http::routers::v1::make_v1_router(app.clone()).with_state(app.clone());
            Self {
                app,
                router,
                dir,
                root,
            }
        }

        async fn chat(&self, id: &str, root: PathBuf) {
            let mut session = crate::chat::types::ChatSession::new(id.into());
            session.work_project_root = Some(root);
            session.trajectory_events_tx = Some(self.app.chat.trajectory_events_tx.clone());
            self.app
                .chat
                .sessions
                .write()
                .await
                .insert(id.into(), Arc::new(tokio::sync::Mutex::new(session)));
        }

        fn project(&self) -> &str {
            crate::event_bus_core::project_id(&self.app.gcx)
        }

        async fn request(
            &self,
            method: &str,
            path: &str,
            value: Value,
            observation: bool,
        ) -> axum::response::Response {
            let mut request = Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .extension(ConnectInfo(std::net::SocketAddr::from((
                    [127, 0, 0, 1],
                    12345,
                ))));
            if observation {
                request = request.header("x-refact-observation", "1");
            }
            self.router
                .clone()
                .oneshot(request.body(Body::from(value.to_string())).unwrap())
                .await
                .unwrap()
        }

        async fn open(&self, observation: bool) -> (axum::body::BoxBody, String) {
            let response = self
                .request("GET", "/event-bus", Value::Null, observation)
                .await;
            assert_eq!(response.status(), StatusCode::OK);
            let mut body = response.into_body();
            let hello = next_frame(&mut body).await;
            assert_eq!(hello["type"], "hello");
            (
                body,
                hello["payload"]["connection_id"].as_str().unwrap().into(),
            )
        }

        async fn control(
            &self,
            connection: &str,
            revision: u64,
            scopes: Vec<Value>,
            observation: bool,
        ) -> StatusCode {
            self.request(
                "POST",
                "/event-bus/control",
                json!({"connection_id":connection,"request_id":revision,"replace":scopes}),
                observation,
            )
            .await
            .status()
        }

        async fn subscribe(&self, keys: Vec<Value>) -> axum::body::BoxBody {
            let (body, id) = self.open(false).await;
            assert_eq!(self.control(&id, 1, keys, false).await, StatusCode::OK);
            body
        }

        fn key(&self, topic: &str, id: &str, variant: Option<&str>) -> Value {
            let mut key = json!({"topic": topic,"scope":{"kind":"project","project_id":self.project(),"resource_id":id}});
            if let Some(variant) = variant {
                key["scope"]["variant"] = json!(variant);
            }
            key
        }

        fn store(&self) -> ReviewStore {
            ReviewStore::open(&self.root).unwrap()
        }
    }

    async fn next_frame(body: &mut axum::body::BoxBody) -> Value {
        let bytes = tokio::time::timeout(Duration::from_secs(5), body.data())
            .await
            .expect("bus frame timed out")
            .unwrap()
            .unwrap();
        serde_json::from_slice(bytes.strip_prefix(b"data:").unwrap()).unwrap()
    }

    async fn projection(body: &mut axum::body::BoxBody, topic: &str) -> Value {
        loop {
            let frame = next_frame(body).await;
            if frame["topic"] == topic {
                assert_eq!(frame["type"], "snapshot", "{frame}");
                return frame["payload"].clone();
            }
        }
    }

    fn create(store: &ReviewStore, owner: &str) -> Review {
        store
            .create(owner, "Original", Origin::Imported, "create")
            .unwrap()
    }

    fn mutate(
        store: &ReviewStore,
        review: &Review,
        actor: Actor,
        operation: Operation,
        key: &str,
    ) -> Review {
        store
            .mutate(
                &review.id,
                Mutation {
                    actor,
                    operation,
                    expected_revision: review.revision,
                    request_key: key.into(),
                    at_ms: 1,
                },
            )
            .unwrap()
    }

    #[tokio::test]
    async fn review_topics_publishes_real_mutation_and_delivery_changes_without_read_side_effects()
    {
        let f = Fixture::new().await;
        f.chat("owner", f.root.clone()).await;
        let store = f.store();
        let review = create(&store, "owner");
        let mut status = f
            .subscribe(vec![f.key("review.status", &review.id, None)])
            .await;
        let mut chat = f
            .subscribe(vec![f.key("review.status", "owner", Some("chat"))])
            .await;
        let mut deliveries = f
            .subscribe(vec![f.key("review.deliveries", &review.id, None)])
            .await;
        assert_eq!(
            projection(&mut status, "review.status").await,
            json!(slim(review.clone()))
        );
        assert_eq!(
            projection(&mut chat, "review.status").await["id"],
            review.id
        );
        assert_eq!(
            projection(&mut deliveries, "review.deliveries").await,
            json!([])
        );
        let actor = Actor {
            id: "remote".into(),
            kind: ActorKind::External,
        };
        let saved = mutate(
            &store,
            &review,
            actor.clone(),
            Operation::CreateThread {
                thread: Thread {
                    id: "thread".into(),
                    target: None,
                    annotation_id: None,
                    anchors: vec![],
                    resolved: false,
                    contributions: vec![],
                },
                contribution: Contribution {
                    id: "contribution".into(),
                    thread_id: "thread".into(),
                    actor,
                    body: "External review comment".into(),
                    created_at_ms: 1,
                    blocks: vec![],
                    chat_message_id: None,
                    context: None,
                },
            },
            "comment",
        );
        assert_eq!(
            projection(&mut status, "review.status").await["revision"],
            saved.revision
        );
        assert_eq!(
            projection(&mut chat, "review.status").await["threads"][0]["id"],
            "thread"
        );
        let pending = store.pending_deliveries(&review.id).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            projection(&mut deliveries, "review.deliveries").await,
            json!(pending)
        );
        let mut late_subscriber = f
            .subscribe(vec![f.key("review.deliveries", &review.id, None)])
            .await;
        assert_eq!(
            projection(&mut late_subscriber, "review.deliveries").await,
            json!(pending)
        );
        assert_eq!(store.pending_deliveries(&review.id).unwrap(), pending);
        let session = f
            .app
            .chat
            .sessions
            .read()
            .await
            .get("owner")
            .cloned()
            .unwrap();
        session
            .lock()
            .await
            .set_runtime_state(crate::chat::types::SessionState::Completed, None);
        assert_eq!(
            projection(&mut deliveries, "review.deliveries").await,
            json!([])
        );
        assert!(store.pending_deliveries(&review.id).unwrap().is_empty());
    }

    #[tokio::test]
    async fn review_topics_projects_stack_creation_and_changes() {
        let f = Fixture::new().await;
        f.chat("owner", f.root.clone()).await;
        let mut bus = f
            .subscribe(vec![f.key("review.status", "owner", Some("stack"))])
            .await;
        assert_eq!(projection(&mut bus, "review.status").await, Value::Null);
        let member = uuid::Uuid::new_v4().to_string();
        let manifest: StackManifest = serde_json::from_value(json!({
            "schema_version":1,"id":"stack","owner_chat_id":"owner","revision":0,"title":"Stack","repository":"test/repo",
            "source":{"kind":"fixture","reference":null},"root_base_ref":"main","root_base_oid":null,
            "scope_choice":{"scope":"single","selected_member_id":member,"confirmed":true,"explicit_request":true},
            "members":[{"id":member,"branch_ref":"feature","declared_base_ref":"main","state":"ready"}]
        })).unwrap();
        let store = f.store();
        let manifest = store.create_stack(manifest, "stack-create").unwrap();
        assert_eq!(projection(&mut bus, "review.status").await, json!(manifest));
        let review = store
            .create_member_review(
                "stack",
                &member,
                0,
                "Member",
                Origin::Imported,
                "member-create",
            )
            .unwrap();
        assert_eq!(
            projection(&mut bus, "review.status").await["members"][0]["review_id"],
            review.id
        );
        let mut member_bus = f
            .subscribe(vec![f.key("review.status", &review.id, None)])
            .await;
        assert_eq!(
            projection(&mut member_bus, "review.status").await["title"],
            "Member"
        );
    }

    #[tokio::test]
    async fn review_topics_reconciles_run_on_agent_revision_not_subscribe() {
        let f = Fixture::new().await;
        f.chat("owner", f.root.clone()).await;
        let record = f
            .app
            .agents
            .create(crate::agents::types::CreateAgentRequest {
                parent_chat_id: "owner".into(),
                parent_root_chat_id: Some("owner".into()),
                parent_tool_call_id: None,
                kind: crate::agents::types::BgAgentKind::Subagent,
                config_name: "subagent".into(),
                title: "Inspect".into(),
                prompt: "inspect fixture".into(),
                target_files: vec![],
                model: "test/default".into(),
                model_type: None,
                goal_summary: None,
                plan_present: false,
                worktree_id: None,
                worktree_branch: None,
            })
            .await
            .unwrap()
            .0;
        let store = f.store();
        let repo = git2::Repository::init(&f.root).unwrap();
        let tree = repo
            .find_tree(repo.index().unwrap().write_tree().unwrap())
            .unwrap();
        let sig = git2::Signature::now("Test", "test@localhost").unwrap();
        let head = repo
            .commit(Some("HEAD"), &sig, &sig, "seed", &tree, &[])
            .unwrap()
            .to_string();
        let candidate = store
            .capture(
                &f.root,
                refact_review_core::CaptureRequest {
                    base_oid: head.clone(),
                    head_oid: head,
                    policy: Default::default(),
                    origin: Origin::Imported,
                },
            )
            .unwrap();
        let candidate_id = candidate.id.clone();
        let review = mutate(
            &store,
            &create(&store, "owner"),
            Actor {
                kind: ActorKind::System,
                id: "runtime".into(),
            },
            Operation::StageCandidate {
                candidate,
            },
            "candidate",
        );
        let saved = mutate(
            &store,
            &review,
            Actor {
                kind: ActorKind::System,
                id: "runtime".into(),
            },
            Operation::PutRun {
                run: Run {
                    id: "run".into(),
                    candidate_id,
                    agent_id: record.agent_id.clone(),
                    purpose: record.title.chars().take(256).collect(),
                    model: Some(record.model),
                    domain: None,
                    status: RunStatus::Queued,
                    started_at_ms: record.created_at.timestamp_millis(),
                    finished_at_ms: None,
                    error: None,
                },
            },
            "create-run",
        );
        let mut bus = f
            .subscribe(vec![f.key("review.status", &review.id, None)])
            .await;
        assert_eq!(
            projection(&mut bus, "review.status").await["revision"],
            saved.revision
        );
        f.app
            .agents
            .mark_running(&record.agent_id, "child".into())
            .await
            .unwrap();
        assert_eq!(
            projection(&mut bus, "review.status").await["runs"][0]["status"],
            "running"
        );
        f.app
            .agents
            .mark_failed(&record.agent_id, "fixture finished".into())
            .await
            .unwrap();
        assert_eq!(
            projection(&mut bus, "review.status").await["runs"][0]["status"],
            "failed"
        );
    }

    #[tokio::test]
    async fn review_topics_authorizes_each_resource_and_does_not_send_foreign_data() {
        let f = Fixture::new().await;
        let foreign_root = f.dir.path().join("foreign");
        std::fs::create_dir(&foreign_root).unwrap();
        f.chat("foreign-owner", foreign_root.clone()).await;
        let foreign = create(&ReviewStore::open(&foreign_root).unwrap(), "foreign-owner");
        let misplaced = create(&f.store(), "foreign-owner");
        let (mut broker, connection) = f.open(false).await;
        let (_observer, observation) = f.open(true).await;
        let mut revision = 1;
        for topic in ["review.status", "review.deliveries"] {
            let authorized = f.key(topic, &foreign.id, None);
            let mut wrong_project = authorized.clone();
            wrong_project["scope"]["project_id"] = json!("another-project");
            assert_eq!(
                f.control(&connection, revision, vec![wrong_project], false)
                    .await,
                StatusCode::FORBIDDEN
            );
            revision += 1;
            for bad in [f.key(topic, "a.b", None), f.key(topic, "a", Some("bad"))] {
                assert_eq!(
                    f.control(&connection, revision, vec![bad], false).await,
                    StatusCode::BAD_REQUEST
                );
                revision += 1;
            }
            assert_eq!(
                f.control(&observation, revision, vec![authorized.clone()], true)
                    .await,
                StatusCode::FORBIDDEN
            );
            assert_eq!(
                f.control(&connection, revision, vec![authorized], false)
                    .await,
                StatusCode::OK
            );
            revision += 1;
            assert_no_data(&mut broker, topic, "unavailable").await;
            let key = f.key(topic, &misplaced.id, None);
            assert_eq!(
                f.control(&connection, revision, vec![key], false).await,
                StatusCode::OK
            );
            revision += 1;
            assert_no_data(&mut broker, topic, "revoked").await;
        }
        for variant in ["chat", "stack"] {
            for owner in ["foreign-owner", "unopened"] {
                let key = f.key("review.status", owner, Some(variant));
                assert_eq!(
                    f.control(&connection, revision, vec![key], false).await,
                    StatusCode::OK
                );
                revision += 1;
                assert_no_data(&mut broker, "review.status", "revoked").await;
            }
        }
        assert!(!f.app.chat.sessions.read().await.contains_key("unopened"));
    }

    async fn assert_no_data(body: &mut axum::body::BoxBody, topic: &str, expected: &str) {
        loop {
            let frame = next_frame(body).await;
            if frame["topic"] == topic {
                assert_ne!(frame["type"], "snapshot");
                if frame["type"] == expected {
                    return;
                }
            }
            if frame["type"] == "topic_error"
                && frame["payload"]["topic"] == topic
                && frame["payload"]["code"] == expected
            {
                return;
            }
        }
    }

    #[tokio::test]
    async fn review_topics_retires_four_passive_routes_and_keeps_explicit_commands() {
        let f = Fixture::new().await;
        f.chat("owner", f.root.clone()).await;
        let review = create(&f.store(), "owner");
        for route in [
            "/reviews/by-chat/owner".into(),
            format!("/reviews/{}", review.id),
            "/review-stacks/by-chat/owner".into(),
            format!("/reviews/{}/delivery-status", review.id),
        ] {
            assert_eq!(
                f.request("GET", &route, Value::Null, false).await.status(),
                StatusCode::NOT_FOUND,
                "{route}"
            );
        }
        assert_eq!(
            f.request(
                "GET",
                &format!("/reviews/{}/history", review.id),
                Value::Null,
                false
            )
            .await
            .status(),
            StatusCode::OK
        );
        assert_eq!(
            f.request(
                "POST",
                &format!("/reviews/{}/pr-sync", review.id),
                json!({"quiet":true}),
                false
            )
            .await
            .status(),
            StatusCode::OK
        );
        assert_eq!(f.request("POST", &format!("/reviews/{}/mutations", review.id), json!({"expected_revision":0,"request_key":"rename","actor":{"kind":"user","id":"user"},"at_ms":1,"operation":{"op":"rename","title":"Renamed"}}), false).await.status(), StatusCode::OK);
        assert_eq!(f.store().load(&review.id).unwrap().title, "Renamed");
    }
}
