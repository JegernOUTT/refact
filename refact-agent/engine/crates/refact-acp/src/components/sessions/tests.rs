use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use async_trait::async_trait;
use futures::FutureExt;

use super::super::bounded::{run, run_paused};
use super::*;
use crate::backend::{Closed, Method, OpenedChat, Workspace, Worktree};
use crate::testing::{reply, workspace, FakeBackend, PROJECT};

const ROOT: &str = "/work/demo";
const TREE: &str = "/cache/worktrees/demo/one";
const ALL: &str = "/trajectories/all";
const COMMANDS: &str = "/chats/*/commands";
const SLEEPING: &str = "b1ef23b532caf0f6";
const STOPPED: &str = "c1ef23b532caf0f6";
const OTHER: &str = "d1ef23b532caf0f6";

type Answer = Result<EngineReply, BackendError>;

/// Several projects, each with an engine of its own.
struct Projects {
    all: Vec<(Project, Arc<FakeBackend>)>,
    /// How often somebody asked for them.
    listed: AtomicUsize,
}

impl Projects {
    fn engine(&self, project_id: &str) -> &Arc<FakeBackend> {
        let found = self
            .all
            .iter()
            .find(|(project, _)| project.id == project_id);
        &found.unwrap().1
    }
}

#[async_trait]
impl Backend for Projects {
    fn version(&self) -> &str {
        "0.0.0-test"
    }

    async fn start(&self) -> Result<(), BackendError> {
        Ok(())
    }

    async fn open_workspace(&self, cwd: &Path) -> Result<Workspace, BackendError> {
        let mut workspace = self.find_workspace(cwd).await?.unwrap();
        workspace.project.awake = true;
        Ok(workspace)
    }

    async fn find_workspace(&self, cwd: &Path) -> Result<Option<Workspace>, BackendError> {
        let found = self.all.iter().find(|(project, _)| project.root == cwd);
        Ok(found.map(|(project, _)| Workspace {
            project: project.clone(),
            cwd: cwd.to_owned(),
            worktree: None,
        }))
    }

    async fn projects(&self) -> Result<Vec<Project>, BackendError> {
        self.listed.fetch_add(1, Ordering::Relaxed);
        // The others come in the meantime.
        tokio::task::yield_now().await;
        Ok(self
            .all
            .iter()
            .map(|(project, _)| project.clone())
            .collect())
    }

    async fn open_chat(&self, project_id: &str, chat: &str) -> Result<OpenedChat, BackendError> {
        self.engine(project_id).open_chat(project_id, chat).await
    }

    async fn call(&self, project_id: &str, call: EngineCall) -> Answer {
        self.engine(project_id).call(project_id, call).await
    }

    async fn open_stream(
        &self,
        project_id: &str,
        call: EngineCall,
    ) -> Result<BoxStream<'static, Result<Value, BackendError>>, BackendError> {
        self.engine(project_id).open_stream(project_id, call).await
    }

    fn subscribe(&self, project_id: &str, topic: Topic) -> Subscription {
        self.engine(project_id).subscribe(project_id, topic)
    }

    fn chat_url(&self, _project_id: &str, _chat_id: &str) -> Option<String> {
        None
    }

    async fn show_setup(&self) -> Result<(), BackendError> {
        Ok(())
    }
}

fn raw(id: &str, minute: u32, more: Value) -> Value {
    let mut row = json!({
        "id": id, "title": format!("Chat {id}"), "created_at": "2026-01-01T00:00:00Z",
        "updated_at": format!("2026-01-01T10:{minute:02}:00.123456+00:00"),
        "model": "claude_code/opus", "mode": "agent", "message_count": 4, "session_state": "idle",
        "root_chat_id": id, "total_lines_added": 0, "total_lines_removed": 0, "tasks_total": 0,
        "tasks_done": 0, "tasks_failed": 0, "total_tokens": 1200, "total_cost_usd": 0.5,
    });
    row.as_object_mut()
        .unwrap()
        .extend(more.as_object().unwrap().clone());
    row
}

fn in_tree(root: &str) -> Value {
    json!({"worktree": {
        "id": "one", "kind": "chat", "root": root, "source_workspace_root": ROOT, "repo_root": ROOT,
        "branch": "refact/chat/one", "enforce": true,
    }})
}

fn serve_rows(backend: &FakeBackend, rows: Vec<Value>) {
    backend.route(Method::Get, ALL, move |_| reply(200, json!(rows)));
}

fn head(rows: Vec<Value>) -> Frame {
    Frame::Snapshot(json!({
        "trajectories": rows,
        "pagination": {"next_cursor": null, "has_more": false, "total_count": 2},
    }))
}

fn id(chat: &str) -> SessionId {
    SessionId::new(chat, PROJECT).unwrap()
}

fn chats(rows: &[SessionRow]) -> Vec<&str> {
    rows.iter().map(|row| row.id.chat_id()).collect()
}

fn at(cwd: &str) -> ListQuery {
    ListQuery {
        cwd: Some(cwd.into()),
        ..ListQuery::default()
    }
}

fn demo(rows: Vec<Value>) -> (Arc<FakeBackend>, Sessions) {
    let backend = FakeBackend::new(ROOT);
    let mut tree = workspace(PROJECT, ROOT);
    tree.cwd = TREE.into();
    tree.worktree = Some(Worktree {
        id: "one".into(),
        root: TREE.into(),
    });
    backend.add_workspace(tree);
    serve_rows(&backend, rows);
    (backend.clone(), Sessions::new(backend))
}

fn lost() -> Answer {
    Err(BackendError::OutcomeUnknown("the reply was lost".into()))
}

#[test]
fn a_row_tells_what_the_engine_knows() {
    run(async {
        let (_backend, sessions) = demo(vec![
            raw(
                "forked",
                3,
                json!({
                    "parent_id": "origin", "link_type": "branch", "session_state": "executing_tools",
                    "archived": true, "worktree": in_tree(TREE)["worktree"],
                }),
            ),
            raw(
                "handoff",
                2,
                json!({
                    "parent_id": "origin", "link_type": "handoff", "title": "New Chat", "model": "",
                    "session_state": "waiting_user_input", "total_cost_usd": null,
                }),
            ),
            raw("draft", 1, json!({"message_count": 0})),
            raw("not/an id", 1, json!({})),
        ]);
        let query = ListQuery {
            worktrees: true,
            archived: ArchiveFilter::All,
            ..at(ROOT)
        };
        let rows = sessions.list(query).await.unwrap().rows;
        assert_eq!(
            rows,
            [
                SessionRow {
                    id: id("forked"),
                    cwd: TREE.into(),
                    title: Some("Chat forked".into()),
                    updated_at: "2026-01-01T10:03:00.123456+00:00".into(),
                    model: Some("claude_code/opus".into()),
                    archived: true,
                    state: RowState::Running,
                    forked_from: Some(id("origin")),
                    own_worktree: true,
                    cost_usd: Some(0.5),
                },
                SessionRow {
                    id: id("handoff"),
                    cwd: ROOT.into(),
                    title: None,
                    updated_at: "2026-01-01T10:02:00.123456+00:00".into(),
                    model: None,
                    archived: false,
                    state: RowState::RequiresAction,
                    forked_from: None,
                    own_worktree: false,
                    cost_usd: None,
                },
            ]
        );
    });
}

#[test]
fn the_worktree_of_an_editor_is_where_a_chat_works_but_not_its_own() {
    run(async {
        let mut adopted = in_tree(TREE);
        adopted["worktree"]["kind"] = json!("adopted");
        let (_backend, sessions) = demo(vec![raw("there", 1, adopted)]);
        let rows = sessions.list(at(TREE)).await.unwrap().rows;
        assert_eq!(chats(&rows), ["there"]);
        assert_eq!(
            (&*rows[0].cwd, rows[0].own_worktree),
            (Path::new(TREE), false)
        );
    });
}

#[test]
fn a_directory_lists_the_chats_that_work_there() {
    run(async {
        let (backend, sessions) = demo(vec![
            raw("main", 1, json!({})),
            raw("tree", 2, in_tree(TREE)),
            raw("elsewhere", 3, in_tree("/cache/worktrees/demo/two")),
            raw("archived", 4, json!({"archived": true})),
        ]);
        let list = |query| async { sessions.list(query).await.unwrap().rows };
        assert_eq!(chats(&list(at(ROOT)).await), ["main"]);
        assert_eq!(chats(&list(at(TREE)).await), ["tree"]);
        let all = |cwd| ListQuery {
            worktrees: true,
            ..at(cwd)
        };
        assert_eq!(chats(&list(all(ROOT)).await), ["elsewhere", "tree", "main"]);
        assert_eq!(chats(&list(all(TREE)).await), ["elsewhere", "tree", "main"]);
        let archived = ListQuery {
            archived: ArchiveFilter::Archived,
            ..at(ROOT)
        };
        assert_eq!(chats(&list(archived).await), ["archived"]);

        let before = backend.calls().len();
        assert_eq!(
            sessions.list(at("/never/seen")).await.unwrap(),
            ListPage::default()
        );
        assert_eq!(backend.calls().len(), before);
    });
}

#[test]
fn pages_are_ordered_complete_and_without_repeats() {
    run(async {
        // Written with different offsets: "b" is the latest although its text sorts last.
        let mut rows = vec![
            raw("b", 0, json!({"updated_at": "2026-01-01T09:30:00-05:00"})),
            raw("a", 0, json!({"updated_at": "2026-01-01T14:29:59Z"})),
        ];
        rows.extend((0..60).map(|n| raw(&format!("same-{n:02}"), 0, json!({}))));
        let (backend, sessions) = demo(rows.clone());

        let first = sessions.list(at(ROOT)).await.unwrap();
        assert_eq!(first.rows.len(), 50);
        assert_eq!(chats(&first.rows[..3]), ["b", "a", "same-00"]);

        // A chat of the first page moves up, and one of the second page is deleted in between.
        rows[5] = raw("same-03", 59, json!({}));
        rows.retain(|row| row["id"] != "same-55");
        serve_rows(&backend, rows);
        let next = |cursor: &Option<String>, limit| ListQuery {
            cursor: cursor.clone(),
            limit,
            ..at(ROOT)
        };
        let second = sessions
            .list(next(&first.next_cursor, Some(5)))
            .await
            .unwrap();
        let third = sessions
            .list(next(&second.next_cursor, Some(6)))
            .await
            .unwrap();
        assert_eq!(third.next_cursor, None);
        let seen: Vec<_> = [&first.rows[..], &second.rows, &third.rows]
            .concat()
            .iter()
            .map(|row| row.id.clone())
            .collect();
        assert_eq!(seen.len(), 61);
        assert_eq!(seen.iter().collect::<BTreeSet<_>>().len(), 61);
    });
}

#[test]
fn an_exactly_full_page_has_no_successor_and_the_limit_is_capped() {
    run(async {
        let rows = |count| {
            (0..count)
                .map(|n| raw(&format!("c{n}"), 0, json!({})))
                .collect()
        };
        let (backend, sessions) = demo(rows(50));
        let page = sessions.list(at(ROOT)).await.unwrap();
        assert_eq!((page.rows.len(), page.next_cursor), (50, None));

        serve_rows(&backend, rows(201));
        let query = ListQuery {
            limit: Some(5000),
            ..at(ROOT)
        };
        let page = sessions.list(query).await.unwrap();
        assert_eq!(page.rows.len(), 200);
        assert!(page.next_cursor.is_some());
    });
}

#[test]
fn a_cursor_belongs_to_its_query() {
    run(async {
        let (_backend, sessions) = demo(vec![raw("a", 1, json!({})), raw("b", 2, json!({}))]);
        let query = ListQuery {
            limit: Some(1),
            ..at(ROOT)
        };
        let cursor = sessions.list(query.clone()).await.unwrap().next_cursor;
        assert!(cursor.is_some());
        for foreign in [
            ListQuery {
                worktrees: true,
                cursor: cursor.clone(),
                ..query.clone()
            },
            ListQuery {
                archived: ArchiveFilter::All,
                cursor: cursor.clone(),
                ..query.clone()
            },
            ListQuery {
                cwd: Some(TREE.into()),
                cursor: cursor.clone(),
                ..query.clone()
            },
            ListQuery {
                cwd: None,
                cursor,
                ..query.clone()
            },
            ListQuery {
                cursor: Some("bm9wZQ".into()),
                ..query
            },
        ] {
            let error = sessions.list(foreign.clone()).await.unwrap_err();
            assert!(
                matches!(error, SessionsError::Invalid(_)),
                "{foreign:?}: {error:?}"
            );
        }
    });
}

fn many() -> (Arc<Projects>, Sessions) {
    let project = |id: &str, root: &str, awake, stopped| {
        let mut project = workspace(id, root).project;
        project.awake = awake;
        project.stopped = stopped;
        let engine = FakeBackend::new(root);
        serve_rows(
            &engine,
            vec![raw(
                &format!("chat-of{}", root.replace('/', "-")),
                1,
                json!({}),
            )],
        );
        (project, engine)
    };
    let all = vec![
        project(PROJECT, "/demo", true, false),
        project(OTHER, "/other", true, false),
        project(SLEEPING, "/sleeping", false, false),
        project(STOPPED, "/stopped", true, true),
    ];
    let projects = Arc::new(Projects {
        all,
        listed: AtomicUsize::default(),
    });
    (projects.clone(), Sessions::new(projects))
}

#[test]
fn without_a_directory_only_awake_projects_are_listed() {
    run(async {
        let (projects, sessions) = many();
        let page = sessions.list(ListQuery::default()).await.unwrap();
        assert_eq!(chats(&page.rows), ["chat-of-demo", "chat-of-other"]);
        assert!(projects.engine(SLEEPING).calls().is_empty());
        assert!(projects.engine(STOPPED).calls().is_empty());

        // One broken engine does not hide the others, but nothing at all is not an empty list.
        let broken = |_: &EngineCall| -> Answer { Err(BackendError::Unavailable("down".into())) };
        projects.engine(OTHER).route(Method::Get, ALL, broken);
        let page = sessions.list(ListQuery::default()).await.unwrap();
        assert_eq!(chats(&page.rows), ["chat-of-demo"]);
        projects.engine(PROJECT).route(Method::Get, ALL, broken);
        assert_eq!(
            sessions.list(ListQuery::default()).await,
            Err(BackendError::Unavailable("down".into()).into())
        );
    });
}

#[test]
fn a_stopped_project_is_refused_and_never_called() {
    run(async {
        let (projects, sessions) = many();
        let chat = SessionId::new("chat-of-stopped", STOPPED).unwrap();
        let results = [
            sessions.list(at("/stopped")).await.map(|_| ()),
            sessions.delete(&chat).await,
            sessions.set_archived(&chat, true).await,
            sessions.rename(&chat, "x").await.map(|_| ()),
            sessions.fork(&chat, None, |_| {}).await.map(|_| ()),
            sessions.watch(Path::new("/stopped")).await.map(|_| ()),
        ];
        for result in results {
            assert!(
                matches!(
                    result,
                    Err(SessionsError::Backend(BackendError::ProjectStopped(_)))
                ),
                "{result:?}"
            );
        }
        assert!(projects.engine(STOPPED).calls().is_empty());
    });
}

#[test]
fn known_ids_are_found_across_projects_in_the_order_asked() {
    run(async {
        let (projects, sessions) = many();
        let session = |chat: &str, project: &str| SessionId::new(chat, project).unwrap();
        let ids = [
            session("chat-of-sleeping", SLEEPING),
            session("gone", PROJECT),
            session("chat-of-demo", PROJECT),
            session("chat-of-stopped", STOPPED),
            session("chat-of-demo", "unknown"),
        ];
        let rows = sessions.get(&ids).await.unwrap();
        assert_eq!(chats(&rows), ["chat-of-sleeping", "chat-of-demo"]);
        assert!(projects.engine(OTHER).calls().is_empty());
        assert_eq!(
            sessions.project(&ids[4]).await,
            Err(SessionsError::NotFound(ids[4].clone()))
        );
    });
}

/// An editor asks this of every chat that it knows.
#[test]
fn reading_what_was_said_wakes_nothing() {
    run(async {
        let (projects, sessions) = many();
        for (chat, project) in [("chat-of-sleeping", SLEEPING), ("chat-of-stopped", STOPPED)] {
            let id = SessionId::new(chat, project).unwrap();
            let read = sessions.transcript(&id, true, |_| true).await;
            assert!(matches!(read, Err(SessionsError::Backend(_))), "{read:?}");
            assert!(projects.engine(project).calls().is_empty(), "{chat}");
        }
        let id = SessionId::new("chat", "unknown").unwrap();
        assert_eq!(sessions.transcript(&id, true, |_| true).await, Ok(None));
    });
}

#[test]
fn whoever_reads_many_chats_asks_for_their_project_once() {
    run_paused(async {
        let (projects, sessions) = many();
        let said = |_: &EngineCall| reply(200, json!({"revision": "v1"}));
        projects
            .engine(PROJECT)
            .route(Method::Get, "/trajectories/chat-of-demo", said);
        let id = SessionId::new("chat-of-demo", PROJECT).unwrap();
        let read = || sessions.transcript(&id, false, |_| true);
        for expected in [1, 2] {
            for (one, another) in [tokio::join!(read(), read()), tokio::join!(read(), read())] {
                assert!(matches!(one, Ok(Some(_))), "{one:?}");
                assert_eq!(one, another);
            }
            assert_eq!(projects.listed.load(Ordering::Relaxed), expected);
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });
}

async fn watched(rows: Vec<Value>) -> (Arc<FakeBackend>, BoxStream<'static, ListChange>, Topic) {
    let (backend, sessions) = demo(rows.clone());
    let topic = Topic::project("history.list");
    backend.publish(topic.clone(), head(rows));
    let changes = sessions.watch(Path::new(ROOT)).await.unwrap();
    (backend, changes, topic)
}

fn updated(id: &str, more: Value) -> Frame {
    let mut event = json!({"type": "updated", "id": id});
    event
        .as_object_mut()
        .unwrap()
        .extend(more.as_object().unwrap().clone());
    Frame::Delta(event)
}

#[test]
fn watching_reports_what_a_list_shows() {
    run(async {
        let (backend, mut changes, topic) =
            watched(vec![raw("a", 1, json!({})), raw("b", 2, in_tree(TREE))]).await;
        let runtime = |state: &str| json!({"mode": "agent", "model": "claude_code/opus", "session_state": state, "message_count": 5});
        for (event, expected) in [
            (updated("a", runtime("generating")), RowState::Running),
            (updated("a", runtime("paused")), RowState::RequiresAction),
            (updated("a", runtime("error")), RowState::Error),
            (updated("a", runtime("completed")), RowState::Idle),
        ] {
            backend.publish(topic.clone(), event);
            let change = changes.next().await.unwrap();
            assert_eq!(chats(&change.changed), ["a"]);
            assert_eq!(change.changed[0].state, expected);
            assert_eq!(change.changed[0].title.as_deref(), Some("Chat a"));
        }

        // None of these is worth a report: only the time, the same kind of state, an unknown event.
        backend.publish(
            topic.clone(),
            updated("a", json!({"updated_at": "2026-01-01T11:00:00Z"})),
        );
        backend.publish(topic.clone(), updated("a", runtime("interrupted")));
        backend.publish(topic.clone(), Frame::Delta(json!({"type": "future"})));
        backend.publish(
            topic.clone(),
            updated("a", json!({"title": "Better", "archived": true})),
        );
        let change = changes.next().await.unwrap();
        let row = &change.changed[0];
        assert_eq!((row.title.as_deref(), row.archived), (Some("Better"), true));
        assert_eq!(row.updated_at, "2026-01-01T11:00:00Z");

        backend.publish(topic.clone(), updated("a", json!({"archived": false})));
        assert!(!changes.next().await.unwrap().changed[0].archived);

        // An event that describes the chat and names no worktree means that it left it.
        backend.publish(topic.clone(), updated("b", json!({"total_cost_usd": 1.5})));
        assert_eq!(
            changes.next().await.unwrap().changed[0].cwd,
            Path::new(TREE)
        );
        backend.publish(topic.clone(), updated("b", runtime("idle")));
        assert_eq!(
            changes.next().await.unwrap().changed[0].cwd,
            Path::new(ROOT)
        );

        backend.publish(
            topic.clone(),
            Frame::Delta(json!({"type": "deleted", "id": "never-seen"})),
        );
        backend.publish(topic, Frame::Delta(json!({"type": "deleted", "id": "b"})));
        let change = changes.next().await.unwrap();
        assert_eq!((change.changed.len(), change.removed), (0, vec![id("b")]));
    });
}

#[test]
fn a_new_chat_appears_with_its_first_message() {
    run(async {
        // An editor opens the session first, and the engine saves it at once.
        let unused = json!({"title": "New Chat", "message_count": 0});
        let (backend, mut changes, topic) = watched(vec![
            raw("a", 1, json!({})),
            raw("early", 2, unused.clone()),
        ])
        .await;
        let mut created = raw("new", 9, unused);
        created["type"] = json!("updated");
        backend.publish(topic.clone(), Frame::Delta(created));
        let event = |state: &str, count: u32| json!({"mode": "agent", "session_state": state, "message_count": count});
        backend.publish(topic.clone(), updated("new", event("idle", 1)));
        let change = changes.next().await.unwrap();
        assert_eq!(
            (chats(&change.changed), change.removed),
            (vec!["new"], Vec::new())
        );
        assert_eq!(change.changed[0].title, None);

        let mut created = raw(
            "in-worktree",
            9,
            json!({"message_count": 1, "unused": true}),
        );
        created["type"] = json!("updated");
        backend.publish(topic.clone(), Frame::Delta(created));
        let mut first = event("idle", 2);
        first["unused"] = json!(false);
        backend.publish(topic.clone(), updated("in-worktree", first));
        let change = changes.next().await.unwrap();
        assert_eq!(chats(&change.changed), ["in-worktree"]);

        // Work shows before the message is recorded, and nothing remains when it comes to nothing.
        backend.publish(topic.clone(), updated("early", event("generating", 0)));
        let change = changes.next().await.unwrap();
        assert_eq!(chats(&change.changed), ["early"]);
        backend.publish(topic, updated("early", event("idle", 0)));
        let change = changes.next().await.unwrap();
        assert_eq!(
            (change.changed.len(), change.removed),
            (0, vec![id("early")])
        );
    });
}

#[test]
fn lists_leave_out_chats_that_nobody_used() {
    run(async {
        let unused = |state: &str| json!({"message_count": 0, "session_state": state});
        let mut rows: Vec<_> = (0..60)
            .map(|n| raw(&format!("unused-{n}"), 30, unused("idle")))
            .collect();
        rows.push(raw("working", 5, unused("generating")));
        rows.push(raw("asking", 4, unused("paused")));
        // The engine noted the worktree in the chat, but nobody has written to it.
        rows.push(raw(
            "in-worktree",
            6,
            json!({"message_count": 1, "unused": true}),
        ));
        rows.push(raw("used", 3, json!({"message_count": 1, "unused": false})));
        rows.extend((0..60).map(|n| raw(&format!("old-{n}"), 0, unused("error"))));
        let (_backend, sessions) = demo(rows);
        let page = |cursor| ListQuery {
            limit: Some(2),
            cursor,
            ..at(ROOT)
        };
        let first = sessions.list(page(None)).await.unwrap();
        assert_eq!(chats(&first.rows), ["working", "asking"]);
        let second = sessions.list(page(first.next_cursor)).await.unwrap();
        assert_eq!(
            (chats(&second.rows), second.next_cursor),
            (vec!["used"], None)
        );

        let rows = sessions.get(&[id("unused-7"), id("used")]).await.unwrap();
        assert_eq!(chats(&rows), ["unused-7", "used"]);
    });
}

#[test]
fn only_a_chat_that_nobody_used_is_deleted_for_being_empty() {
    run(async {
        let (backend, sessions) = demo(Vec::new());
        for (answer, expected) in [
            (reply(200, json!({"status": "ok"})), Ok(true)),
            (
                reply(404, json!({"detail": "Trajectory not found"})),
                Ok(true),
            ),
            (
                reply(
                    409,
                    json!({"code": "chat_not_empty", "error": "It has messages"}),
                ),
                Ok(false),
            ),
            (
                reply(409, json!({"detail": "Trajectory deletion is in progress"})),
                Err(SessionsError::Refused(
                    "Trajectory deletion is in progress".into(),
                )),
            ),
            // It is not looked up either: a chat that is gone or empty would tell nothing more.
            (lost(), Err(lost().unwrap_err().into())),
        ] {
            let before = backend.calls().len();
            backend.route(Method::Delete, "/trajectories/a", move |_| answer.clone());
            assert_eq!(sessions.delete_if_empty(&id("a")).await, expected);
            assert_eq!(backend.calls().len(), before + 1);
        }
        let query = |name: &str, value: &str| (name.to_owned(), value.to_owned());
        for call in backend.calls_to(Method::Delete, "/trajectories/a") {
            assert_eq!(
                call.query,
                [query("mode", "keep_work"), query("if_empty", "true")]
            );
        }
    });
}

#[test]
fn a_restarted_engine_reports_only_the_differences() {
    run(async {
        let old = vec![
            raw("a", 1, json!({})),
            raw("b", 2, json!({})),
            raw("older", 0, json!({})),
        ];
        let (backend, mut changes, topic) = watched(old).await;

        // Before it has found its chats, and while it cannot answer, nothing is lost.
        backend.publish(topic.clone(), Frame::Stale("the engine restarts".into()));
        serve_rows(&backend, Vec::new());
        backend.publish(topic.clone(), head(Vec::new()));
        assert!(changes.next().now_or_never().is_none());
        backend.route(Method::Get, ALL, |_| {
            Err(BackendError::Unavailable("starting".into()))
        });
        backend.publish(topic.clone(), head(vec![raw("a", 1, json!({}))]));
        assert!(changes.next().now_or_never().is_none());

        // "older" is missing from the head of the list only, "b" was deleted meanwhile.
        let renamed = raw("a", 5, json!({"title": "Renamed"}));
        serve_rows(&backend, vec![renamed.clone(), raw("older", 0, json!({}))]);
        backend.publish(topic, head(vec![renamed]));
        let change = changes.next().await.unwrap();
        assert_eq!(chats(&change.changed), ["a"]);
        assert_eq!(change.removed, [id("b")]);
    });
}

#[test]
fn watching_ends_with_its_topic_and_at_once_for_an_unknown_directory() {
    run(async {
        let (backend, mut changes, topic) = watched(vec![raw("a", 1, json!({}))]).await;
        backend.publish(topic, Frame::Closed(Closed::Ended("gone".into())));
        assert_eq!(changes.next().await, None);

        let sessions = Sessions::new(backend);
        let mut unknown = sessions.watch(Path::new("/never/seen")).await.unwrap();
        assert_eq!(unknown.next().await, None);
    });
}

#[test]
fn renaming_goes_to_an_existing_chat_and_keeps_the_title() {
    run(async {
        let (backend, sessions) = demo(Vec::new());
        backend.add_chat("a", None);
        backend.route(Method::Post, COMMANDS, |_| {
            reply(200, json!({"status": "applied"}))
        });
        let title = sessions.rename(&id("a"), "  My \n title ").await.unwrap();
        assert_eq!(title, "My title");
        let command = backend.calls_to(Method::Post, "/chats/a/commands")[0]
            .body
            .clone()
            .unwrap();
        assert_eq!(command["type"], "set_params");
        assert_eq!(
            command["patch"],
            json!({"title": "My title", "is_title_generated": false})
        );

        let error = sessions.rename(&id("a"), " \n").await.unwrap_err();
        assert!(matches!(error, SessionsError::Invalid(_)));
        // The engine would create a chat it does not have.
        assert_eq!(
            sessions.rename(&id("b"), "x").await,
            Err(SessionsError::NotFound(id("b")))
        );
        assert_eq!(backend.calls_to(Method::Post, COMMANDS).len(), 1);
    });
}

#[test]
fn a_lost_reply_is_settled_by_the_chat_and_never_repeated() {
    run(async {
        let (backend, sessions) = demo(vec![raw("a", 1, json!({"archived": true}))]);
        backend.add_chat("a", None);
        backend.publish(
            Topic::chat("chat.settings", "a"),
            Frame::Snapshot(
                json!({"thread": {"id": "a", "title": "New"}, "settings_revision": "r"}),
            ),
        );
        backend.route(Method::Post, COMMANDS, |_| lost());
        backend.route(Method::Post, "/trajectories/*/archive", |_| lost());
        backend.route(Method::Delete, "/trajectories/*", |_| lost());
        let unknown: SessionsError = lost().unwrap_err().into();

        assert_eq!(sessions.rename(&id("a"), "New").await, Ok("New".into()));
        assert_eq!(
            sessions.rename(&id("a"), "Newer").await,
            Err(unknown.clone())
        );
        assert_eq!(sessions.set_archived(&id("a"), true).await, Ok(()));
        assert_eq!(
            sessions.set_archived(&id("a"), false).await,
            Err(unknown.clone())
        );
        assert_eq!(sessions.delete(&id("a")).await, Err(unknown));
        assert_eq!(sessions.delete(&id("b")).await, Ok(()));
        let changes = |method, path| backend.calls_to(method, path).len();
        assert_eq!(changes(Method::Post, COMMANDS), 2);
        assert_eq!(changes(Method::Post, "/trajectories/*/archive"), 2);
        assert_eq!(changes(Method::Delete, "/trajectories/*"), 2);
    });
}

#[test]
fn archiving_and_deleting_pass_the_engines_answer_on() {
    run(async {
        let (backend, sessions) = demo(Vec::new());
        let answers = Mutex::new(
            vec![
                reply(200, json!({"id": "a", "archived": true})),
                reply(404, json!({"detail": "Trajectory not found"})),
            ]
            .into_iter(),
        );
        backend.route(Method::Post, "/trajectories/a/archive", move |_| {
            answers.lock().unwrap().next().unwrap()
        });
        assert_eq!(sessions.set_archived(&id("a"), true).await, Ok(()));
        let missing = sessions.set_archived(&id("a"), false).await;
        assert_eq!(missing, Err(SessionsError::NotFound(id("a"))));
        let bodies: Vec<_> = backend
            .calls_to(Method::Post, "/trajectories/a/archive")
            .into_iter()
            .map(|call| call.body.unwrap())
            .collect();
        assert_eq!(
            bodies,
            [json!({"archived": true}), json!({"archived": false})]
        );

        let refusal = "This chat controls durable goal work.";
        backend.route(Method::Delete, "/trajectories/a", move |_| {
            reply(409, json!({"detail": refusal}))
        });
        assert_eq!(
            sessions.delete(&id("a")).await,
            Err(SessionsError::Refused(refusal.into()))
        );
        let call = &backend.calls_to(Method::Delete, "/trajectories/a")[0];
        assert_eq!(call.query, [("mode".to_owned(), "keep_work".to_owned())]);
    });
}

fn message(id: &str, role: &str, content: &str) -> Value {
    json!({"message_id": id, "role": role, "content": content})
}

fn chat_state(more: Value, messages: Vec<Value>) -> Frame {
    let mut state = json!({
        "type": "snapshot", "chat_id": "x", "seq": "3", "messages": messages,
        "thread": {"id": "x", "title": "New Chat", "model": "groq/qwen", "mode": "review"},
        "runtime": {"state": "idle"}, "history": {"start": 0, "revision": "r1"},
    });
    state
        .as_object_mut()
        .unwrap()
        .extend(more.as_object().unwrap().clone());
    Frame::Snapshot(state)
}

/// A chat "a" with two turns, and an engine that creates "copy" for its fork.
fn forkable(state: &str, extra: Vec<Value>) -> (Arc<FakeBackend>, Sessions) {
    let (backend, sessions) = demo(Vec::new());
    backend.add_chat("a", None);
    let mut messages = vec![
        message("m1", "user", "Hello"),
        message("m2", "assistant", "Hi"),
        message("m3", "user", "Fix it"),
        json!({"message_id": "m4", "role": "assistant", "content": "", "deferred_output": true}),
        message("m5", "event", "a hidden note"),
    ];
    messages.extend(extra);
    backend.publish(
        Topic::chat("chat.thread", "a"),
        chat_state(json!({"runtime": {"state": state}}), messages),
    );
    backend.route(Method::Get, "/chats/a/messages/*", |call| {
        match call.path.rsplit('/').next().unwrap() {
            "m0" => reply(200, message("m0", "user", "Earlier")),
            "m2" => reply(200, message("m2", "assistant", "Hi")),
            "m4" => reply(200, message("m4", "assistant", "Fixed")),
            _ => reply(404, Value::Null),
        }
    });
    backend.route(Method::Post, "/chats", |_| {
        reply(
            200,
            json!({"status": "created", "chat_id": "copy", "settings_revision": "r"}),
        )
    });
    backend.publish(
        Topic::chat("chat.thread", "copy"),
        chat_state(json!({}), Vec::new()),
    );
    backend.route(Method::Post, "/chats/copy/commands", |_| {
        reply(202, json!({"status": "accepted"}))
    });
    (backend, sessions)
}

fn added(message: Value) -> Frame {
    Frame::Delta(
        json!({"type": "message_added", "chat_id": "copy", "message": message, "index": 0}),
    )
}

fn forks(backend: &FakeBackend) -> usize {
    backend.calls_to(Method::Post, "/chats").len()
}

#[test]
fn a_fork_is_done_when_the_new_chat_holds_the_last_message() {
    run(async {
        let (backend, sessions) = forkable("idle", Vec::new());
        let fork = tokio::spawn(async move { sessions.fork(&id("a"), None, |_| {}).await });
        let command = backend
            .wait_for_call(Method::Post, "/chats/copy/commands", 0)
            .await
            .body
            .unwrap();
        assert_eq!(command["type"], "branch_from_chat");
        assert_eq!(command["source_chat_id"], "a");
        assert_eq!(command["up_to_message_id"], "m5");
        let creation = backend.calls_to(Method::Post, "/chats")[0]
            .body
            .clone()
            .unwrap();
        assert_eq!(
            creation["seed"],
            json!({"model": "groq/qwen", "mode": "review"})
        );

        let topic = Topic::chat("chat.thread", "copy");
        for (role, content) in [("user", "Hello"), ("assistant", "Hi"), ("user", "Fix it")] {
            backend.publish(topic.clone(), added(message("new", role, content)));
        }
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert!(!fork.is_finished());
        backend.publish(topic, added(message("new", "assistant", "Fixed")));
        assert_eq!(fork.await.unwrap(), Ok(id("copy")));
        assert_eq!(forks(&backend), 1);
    });
}

#[test]
fn a_fork_can_end_at_an_earlier_message_and_leaves_out_an_unfinished_answer() {
    run(async {
        for (last, state, extra, up_to, tail) in [
            (
                Some("m2"),
                "idle",
                Vec::new(),
                "m2",
                message("n", "assistant", "Hi"),
            ),
            (
                Some("m0"),
                "idle",
                Vec::new(),
                "m0",
                message("n", "user", "Earlier"),
            ),
            (
                None,
                "generating",
                vec![message("draft", "assistant", "Let me")],
                "m5",
                message("n", "assistant", "Fixed"),
            ),
        ] {
            let (backend, sessions) = forkable(state, extra);
            let fork = tokio::spawn(async move { sessions.fork(&id("a"), last, |_| {}).await });
            let command = backend
                .wait_for_call(Method::Post, "/chats/copy/commands", 0)
                .await
                .body
                .unwrap();
            assert_eq!(command["up_to_message_id"], up_to);
            // The stream was interrupted, so the whole state arrives instead of the single messages.
            let topic = Topic::chat("chat.thread", "copy");
            backend.publish(topic.clone(), Frame::Stale("lagged".into()));
            // The engine closes the calls that only the original can answer.
            let closed = message("t", "tool", "No result here");
            let messages = vec![tail, closed, message("e", "event", "note")];
            backend.publish(topic, chat_state(json!({}), messages));
            assert_eq!(fork.await.unwrap(), Ok(id("copy")));
        }
    });
}

#[test]
fn nothing_is_created_for_a_message_the_chat_does_not_have() {
    run(async {
        let (backend, sessions) = forkable("idle", Vec::new());
        let error = sessions
            .fork(&id("a"), Some("../m9"), |_| {})
            .await
            .unwrap_err();
        assert!(matches!(error, SessionsError::Invalid(_)), "{error:?}");
        let missing = sessions.fork(&id("b"), None, |_| {}).await;
        assert_eq!(missing, Err(SessionsError::NotFound(id("b"))));
        assert_eq!(forks(&backend), 0);
    });
}

#[test]
fn a_refused_copy_is_an_error() {
    run(async {
        let (backend, sessions) = forkable("idle", Vec::new());
        let fork = tokio::spawn(async move { sessions.fork(&id("a"), None, |_| {}).await });
        let command = backend
            .wait_for_call(Method::Post, "/chats/copy/commands", 0)
            .await
            .body
            .unwrap();
        let ack = |request: &Value, accepted: bool| {
            Frame::Delta(json!({
                "type": "ack", "client_request_id": request, "accepted": accepted,
                "result": {"error": "Branch checkout is unavailable"},
            }))
        };
        let topic = Topic::chat("chat.thread", "copy");
        backend.publish(topic.clone(), ack(&json!("another request"), false));
        backend.publish(topic.clone(), ack(&command["client_request_id"], true));
        backend.publish(topic, ack(&command["client_request_id"], false));
        assert_eq!(
            fork.await.unwrap(),
            Err(SessionsError::Refused(
                "Branch checkout is unavailable".into()
            ))
        );
    });
}

#[test]
fn an_unknown_outcome_never_repeats_a_step_of_the_fork() {
    run_paused(async {
        // The chat may have been created.
        let (backend, sessions) = forkable("idle", Vec::new());
        backend.route(Method::Post, "/chats", |_| lost());
        assert_eq!(
            sessions.fork(&id("a"), None, |_| {}).await,
            Err(lost().unwrap_err().into())
        );
        assert_eq!(forks(&backend), 1);

        // The copy was ordered, but the reply was lost: the new chat tells.
        let (backend, sessions) = forkable("idle", Vec::new());
        backend.route(Method::Post, "/chats/copy/commands", |_| lost());
        let fork = tokio::spawn(async move { sessions.fork(&id("a"), None, |_| {}).await });
        backend
            .wait_for_call(Method::Post, "/chats/copy/commands", 0)
            .await;
        let topic = Topic::chat("chat.thread", "copy");
        backend.publish(topic, added(message("n", "assistant", "Fixed")));
        assert_eq!(fork.await.unwrap(), Ok(id("copy")));

        // Nothing ever arrives.
        let (backend, sessions) = forkable("idle", Vec::new());
        let error = sessions.fork(&id("a"), None, |_| {}).await.unwrap_err();
        assert!(
            matches!(
                error,
                SessionsError::Backend(BackendError::OutcomeUnknown(_))
            ),
            "{error:?}"
        );
        assert_eq!(
            backend.calls_to(Method::Post, "/chats/copy/commands").len(),
            1
        );
    });
}
