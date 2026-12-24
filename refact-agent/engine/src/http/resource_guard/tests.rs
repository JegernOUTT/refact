use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use refact_auth_core::{AccountStore, InviteAccess, InviteExpiry, InviteRole, ProjectId};
use refact_runtime_api::caller::{Account, AccountId};
use refact_runtime_api::event_bus::topic_access::AccessClass;
use refact_runtime_api::route_access::{RouteMethod, ROUTE_CLASSES};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::Mutex;

use super::*;
use crate::chat::types::{ChatOwnerId, ChatSession};
use crate::event_bus_core::project_access::ProjectAccess;
use crate::tasks::{storage, types::TaskOwnerId};

const OTHER: &str = "11111111111111111111111111111111";

#[tokio::test]
async fn access_inventory_masks_disk_until_replacement_metadata_is_available() {
    let f = Fixture::new().await;
    let id = "replace-me";
    f.save(id, Some(f.id().as_str()), None, None);
    let snapshot = || access_for(&f.app, &f.user.caller, &f.root);
    assert!(snapshot().await.unwrap().allows_chat(id));
    f.live(id, f.id().as_str(), None).await;
    let previous = f.app.chat.sessions.committed_session(id).unwrap();
    assert!(snapshot().await.unwrap().allows_chat(id));

    let mut replacement = ChatSession::new(id.into());
    replacement.work_project_root = Some(f.root.clone());
    let replacement = Arc::new(Mutex::new(replacement));
    let mut held = replacement.lock().await;
    f.app
        .chat
        .sessions
        .write()
        .await
        .insert(id.into(), replacement.clone());
    // Publish from the displaced owner after the replacement committed. Neither it nor the
    // on-disk owner may authorize the current (still locked and unpublished) chat.
    previous.lock().await.increment_version();
    let access = tokio::time::timeout(Duration::from_secs(3), snapshot())
        .await
        .expect("unpublished live owner must not block inventory")
        .unwrap();
    assert!(!access.allows_chat(id));
    held.thread.created_by = Some(ChatOwnerId::parse(OTHER).unwrap());
    drop(held);
    assert!(!snapshot().await.unwrap().allows_chat(id));

    let mut held = replacement.lock().await;
    held.thread.created_by = ChatOwnerId::parse(f.id().as_str());
    held.increment_version();
    assert!(tokio::time::timeout(Duration::from_secs(3), snapshot())
        .await
        .unwrap()
        .unwrap()
        .allows_chat(id));
    held.close_event_channel();
    assert!(!tokio::time::timeout(Duration::from_secs(3), snapshot())
        .await
        .unwrap()
        .unwrap()
        .allows_chat(id));
}

fn selected(keys: &[&str]) -> Grant {
    Grant::Selected {
        keys: keys.iter().map(|key| key.parse().unwrap()).collect(),
    }
}

struct Fixture {
    _temp: TempDir,
    app: AppState,
    root: PathBuf,
    grants: GrantStore,
    user: RequestIdentity,
    owner: RequestIdentity,
}

impl Fixture {
    async fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().join("project");
        fs::create_dir(&project_dir).unwrap();
        let root = dunce::canonicalize(project_dir).unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            temp.path().join("cache"),
            temp.path().join("config"),
        )
        .await;
        gcx.documents_state
            .workspace_folders
            .lock()
            .unwrap()
            .push(root.clone());
        let app = AppState::from_gcx(gcx).await;
        let auth = temp.path().join("config/accounts.json");
        let project_root = root.clone();
        let (user, owner, grants) = tokio::task::spawn_blocking(move || {
            let accounts = Arc::new(AccountStore::new(auth).unwrap());
            let project = ProjectId::parse("test-project").unwrap();
            let grants = GrantStore::new(&project_root).unwrap();
            let password = "temporary fixture passphrase";
            accounts.bootstrap_first_admin("Alice", password).unwrap();
            let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
            let role = InviteRole::User(InviteAccess::Selected {
                keys: BTreeSet::new(),
            });
            let invite = accounts
                .issue_invite(&project, role, 1, InviteExpiry::OneDay, now)
                .unwrap();
            let accepted = ProjectAccess::new(&accounts, &project, &grants)
                .accept_invite(invite.code().as_str(), "Bob", password, now)
                .unwrap();
            let user = RequestIdentity::for_test(
                accounts.clone(),
                project_root.clone(),
                project.clone(),
                false,
                Some(accepted.session().token().as_str()),
            );
            let owner = RequestIdentity::for_test(accounts, project_root, project, true, None);
            (user, owner, grants)
        })
        .await
        .unwrap();
        Self {
            _temp: temp,
            root,
            app,
            user,
            owner,
            grants,
        }
    }

    fn id(&self) -> &AccountId {
        let Caller::Account(account) = &self.user.caller else {
            panic!("expected account")
        };
        assert_eq!(account.role, AccountRole::User);
        &account.id
    }

    fn save(&self, id: &str, owner: Option<&str>, parent: Option<&str>, root: Option<&str>) {
        let dir = self.root.join(".refact/trajectories");
        fs::create_dir_all(&dir).unwrap();
        let data = json!({"id":id, "title":format!("Title {id}"), "created_by":owner,
            "model":"test", "mode":"agent", "tool_use":"agent", "messages":[],
            "created_at":"2025-01-01T00:00:00Z", "updated_at":"2025-01-01T00:00:00Z",
            "parent_id":parent, "root_chat_id":root});
        fs::write(
            dir.join(format!("{id}.json")),
            serde_json::to_vec(&data).unwrap(),
        )
        .unwrap();
    }

    async fn live(&self, id: &str, owner: &str, task: Option<&str>) {
        let mut session = ChatSession::new(id.into());
        session.work_project_root = Some(self.root.clone());
        session.thread.created_by = Some(ChatOwnerId::parse(owner).unwrap());
        session.thread.task_meta = task.map(|id| crate::chat::types::TaskMeta {
            task_id: id.into(),
            role: "planner".into(),
            ..Default::default()
        });
        self.app
            .chat
            .sessions
            .write()
            .await
            .insert(id.into(), Arc::new(Mutex::new(session)));
    }

    async fn check(
        &self,
        verb: &str,
        template: &str,
        uri: &str,
        data: Value,
    ) -> Result<(), StatusCode> {
        let bytes = serde_json::to_vec_pretty(&data).unwrap();
        let mut request = Request::builder()
            .method(verb)
            .uri(uri)
            .body(Body::from(bytes.clone()))
            .unwrap();
        let result = authorize_request(&self.app, &self.user, template, &mut request).await;
        if result.is_ok() {
            assert_eq!(
                hyper::body::to_bytes(request.into_body())
                    .await
                    .unwrap()
                    .as_ref(),
                bytes
            );
        }
        result
    }

    async fn access(&self) -> AccessSnapshot {
        access_for(&self.app, &self.user.caller, &self.root)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn canonical_choices_and_snapshots_cover_disk_live_task_ancestry_and_revocation() {
    let f = Fixture::new().await;
    let mine = f.id().as_str();
    let empty = f.access().await;
    assert!(empty.has_project_access());
    assert_eq!(empty.grant(), Some(&selected(&[])));
    f.grants.replace(f.id(), None).unwrap();
    assert!(!f.access().await.has_project_access());
    f.save("legacy", None, None, None);
    f.save("root", Some(OTHER), None, Some("root"));
    f.save("child", Some(mine), Some("root"), None);
    f.save("descendant", Some(mine), Some("child"), Some("root"));
    f.save("cycle", Some(mine), Some("cycle"), None);
    f.save("orphan", Some(mine), None, Some("missing"));
    f.save("mine", Some(OTHER), None, None);
    f.live("mine", mine, None).await;
    let task = storage::create_task_with_owner(
        f.app.gcx.clone(),
        "Project task",
        TaskOwnerId::parse(OTHER),
    )
    .await
    .unwrap();
    f.live("planner", mine, Some(&task.id)).await;
    f.save("card", Some(mine), Some("planner"), Some("planner"));
    let own = f.access().await;
    assert!(own.has_project_access() && own.allows_chat("mine"));
    assert!(!own.allows_task(&task.id));
    for id in [
        "root",
        "legacy",
        "child",
        "descendant",
        "cycle",
        "orphan",
        "planner",
        "card",
    ] {
        assert!(!own.allows_chat(id), "{id}");
    }
    assert_eq!(choices(&f.app, &f.user).await.unwrap_err(), DENIED);
    let items = choices(&f.app, &f.owner).await.unwrap();
    assert_eq!(
        serde_json::to_value(&items).unwrap(),
        json!([
            {"key":"chat:legacy", "title":"Title legacy"},
            {"key":"chat:mine", "title":"New Chat", "ownerAccountId":mine},
            {"key":"chat:root", "title":"Title root", "ownerAccountId":OTHER},
            {"key":format!("task:{}", task.id), "title":"Project task", "ownerAccountId":OTHER}
        ])
    );
    let admin = Caller::Account(Account {
        id: AccountId::new(OTHER).unwrap(),
        role: AccountRole::Admin,
    });
    assert!(items[0].allowed(&admin, None));
    assert!(!items[0].allowed(&f.user.caller, Some(&Grant::Everything {})));
    let grant = selected(&["chat:legacy", "chat:root", &format!("task:{}", task.id)]);
    f.grants.replace(f.id(), Some(grant.clone())).unwrap();
    let shared = f.access().await;
    assert_eq!(shared.grant(), Some(&grant));
    assert!(shared.allows_task(&task.id));
    for id in ["legacy", "root", "child", "descendant", "planner", "card"] {
        assert!(shared.allows_chat(id), "{id}");
    }
    f.grants
        .replace(f.id(), Some(Grant::Everything {}))
        .unwrap();
    let everything = f.access().await;
    assert!(everything.allows_chat("child") && everything.allows_task(&task.id));
    assert!(!everything.allows_chat("legacy"));
    f.grants
        .replace(f.id(), Some(Grant::AllProject {}))
        .unwrap();
    let all = f.access().await;
    assert!(all.allows_chat("legacy") && all.allows_chat("descendant"));
    assert!(all.allows_chat("planner") && all.allows_task(&task.id));
    assert!(!all.allows_chat("orphan") && !all.allows_chat("cycle"));
    f.grants.replace(f.id(), None).unwrap();
    assert_eq!(f.access().await, own);
}

#[tokio::test]
async fn collaboration_lookups_resolve_one_project_chat_and_judge_each_reader() {
    let f = Fixture::new().await;
    let mine = f.id().as_str();
    f.save("root", Some(OTHER), None, Some("root"));
    f.save("child", Some(mine), Some("root"), None);
    f.save("own", Some(mine), None, None);
    let choice = project_chat(&f.app, &f.root, "child").await.unwrap();
    assert_eq!(choice.key.to_string(), "chat:root");
    assert_eq!(choice.owner_account_id.as_deref(), Some(OTHER));
    for missing in ["missing", "../root", ""] {
        assert_eq!(
            project_chat(&f.app, &f.root, missing).await.unwrap_err(),
            DENIED,
            "{missing}"
        );
    }
    assert!(f.app.chat.sessions.read().await.is_empty());
    let admin = Caller::Account(Account {
        id: AccountId::new(OTHER).unwrap(),
        role: AccountRole::Admin,
    });
    let callers = [
        f.user.caller.clone(),
        admin,
        Caller::Owner,
        Caller::Unauthenticated,
    ];
    assert_eq!(
        readers(&choice, &f.root, &callers).await.unwrap(),
        [false, true, true, false]
    );
    let own = project_chat(&f.app, &f.root, "own").await.unwrap();
    assert_eq!(readers(&own, &f.root, &callers[..1]).await.unwrap(), [true]);
    f.grants
        .replace(f.id(), Some(selected(&["chat:root"])))
        .unwrap();
    assert_eq!(
        readers(&choice, &f.root, &callers).await.unwrap(),
        [true, true, true, false]
    );
    let mut visible: Vec<_> = f.access().await.chat_ids().map(str::to_owned).collect();
    visible.sort();
    assert_eq!(visible, ["child", "own", "root"]);
    f.grants.replace(f.id(), Some(selected(&[]))).unwrap();
    let visible: Vec<_> = f.access().await.chat_ids().map(str::to_owned).collect();
    assert_eq!(visible, ["own"]);
}

#[tokio::test]
async fn the_inbox_admits_project_members_only() {
    let f = Fixture::new().await;
    let inbox = "/collaboration/inbox";
    assert_eq!(
        f.check("GET", inbox, "/v1/collaboration/inbox", Value::Null)
            .await,
        Ok(())
    );
    f.grants.replace(f.id(), None).unwrap();
    assert_eq!(
        f.check("GET", inbox, "/v1/collaboration/inbox", Value::Null)
            .await,
        Err(DENIED)
    );
    f.save("own", Some(f.id().as_str()), None, None);
    assert_eq!(
        f.check("GET", inbox, "/v1/collaboration/inbox", Value::Null)
            .await,
        Ok(())
    );
    for verb in ["POST", "DELETE"] {
        assert_eq!(
            f.check(verb, inbox, "/v1/collaboration/inbox", json!({}))
                .await,
            Err(DENIED),
            "{verb}"
        );
    }
}

#[tokio::test]
async fn ambiguous_archives_are_denied_for_member_rest_and_snapshots_only() {
    let f = Fixture::new().await;
    let mine = f.id().as_str();
    f.save("distinct", Some(mine), None, None);
    f.save("duplicate", Some(mine), None, None);
    f.save("conflict", Some(mine), None, None);
    let check = |id: &str| {
        let uri = format!("/v1/chats/{id}/history");
        let fixture = &f;
        async move {
            fixture
                .check("GET", "/chats/:chat_id/history", &uri, json!({}))
                .await
        }
    };
    assert_eq!(check("duplicate").await, Ok(()));
    assert!(f.access().await.allows_chat("duplicate"));
    let dir = f.root.join(".refact/trajectories");
    for (id, dest) in [
        ("duplicate", dir.join("another-folder")),
        (
            "conflict",
            f.root.join(".refact/tasks/task-b/trajectories/planner"),
        ),
    ] {
        fs::create_dir_all(&dest).unwrap();
        fs::copy(
            dir.join(format!("{id}.json")),
            dest.join(format!("{id}.json")),
        )
        .unwrap();
    }
    let snapshot = f.access().await;
    for id in ["duplicate", "conflict"] {
        assert!(!snapshot.allows_chat(id), "{id}");
        assert_eq!(check(id).await, Err(DENIED), "{id}");
    }
    assert!(snapshot.allows_chat("distinct"));
    assert_eq!(check("distinct").await, Ok(()));
    assert!(f.app.chat.sessions.read().await.is_empty());
}

#[tokio::test]
async fn every_resource_path_checks_the_bound_chat_or_task_before_dispatch() {
    let f = Fixture::new().await;
    let granted = storage::create_task_with_owner(
        f.app.gcx.clone(),
        "A",
        TaskOwnerId::parse(f.id().as_str()),
    )
    .await
    .unwrap();
    let private =
        storage::create_task_with_owner(f.app.gcx.clone(), "B", TaskOwnerId::parse(OTHER))
            .await
            .unwrap();
    f.live("allowed", OTHER, Some(&granted.id)).await;
    f.live("private", f.id().as_str(), Some(&private.id)).await;
    let mut cases = 0;
    for (method, template, class) in ROUTE_CLASSES {
        if !matches!(class, AccessClass::Chat | AccessClass::Task)
            || !(template.contains(":chat_id") || template.contains(":task_id"))
        {
            continue;
        }
        let verb = match method {
            RouteMethod::Get => "GET",
            RouteMethod::Post => "POST",
            RouteMethod::Patch => "PATCH",
            RouteMethod::Put => "PUT",
            RouteMethod::Delete => "DELETE",
            _ => panic!("{template}"),
        };
        let json = match template {
            "/chats/:chat_id/commands" => json!({"type":"abort", "client_request_id":"stop"}),
            "/tasks/:task_id/board" => {
                json!({"action":"move_card", "id":"card", "column":"planned", "rev":1})
            }
            "/tasks/:task_id/planner-chats/from-transition" => json!({"source_chat_id":"allowed"}),
            "/tasks/:task_id/meta" => json!({"name":"Renamed"}),
            _ if template.ends_with("/comments") => {
                json!({"body":"A comment", "author_role":"user"})
            }
            _ => json!({}),
        };
        let uri = |chat: &str, task: &str| {
            format!("/v1{template}")
                .replace(":chat_id", chat)
                .replace(":task_id", task)
                .replace(":card_id", "card")
                .replace(":filename", "note.md")
                .replace(":slug", "plan")
                .replace(":message_id", "msg")
                .replace(":job_id", "job")
                .replace(":client_request_id", "req")
        };
        let ok = uri("allowed", &granted.id);
        assert_eq!(
            f.check(verb, template, &ok, json.clone()).await,
            Ok(()),
            "{template}"
        );
        let bad = uri("private", &private.id);
        assert_eq!(
            f.check(verb, template, &bad, json).await,
            Err(DENIED),
            "{template}"
        );
        cases += 1;
    }
    assert!(cases >= 40);
    for encoded in ["%61llowed", "allowed%2Fprivate", "allowed%00", "allowed%ff"] {
        let path = format!("/chats/{encoded}/history");
        assert_eq!(
            f.check("GET", "/chats/:chat_id/history", &path, Value::Null)
                .await,
            Err(DENIED)
        );
    }
    let board = "/tasks/:task_id/board";
    for forged in [
        json!({"action":"assign_agent", "agent_chat_id":"private"}),
        json!({"action":"add_comment", "author_role":"planner", "author_id":"allowed"}),
    ] {
        assert_eq!(
            f.check(
                "POST",
                board,
                &board.replace(":task_id", &granted.id),
                forged
            )
            .await,
            Err(DENIED)
        );
    }
    let transition = "/tasks/:task_id/planner-chats/from-transition";
    let url = transition.replace(":task_id", &granted.id);
    assert_eq!(
        f.check(
            "POST",
            transition,
            &url,
            json!({"source_chat_id":"private"})
        )
        .await,
        Err(DENIED)
    );
    let deletion = "/tasks/:task_id/planner-chats/:chat_id";
    let url = deletion
        .replace(":task_id", &granted.id)
        .replace(":chat_id", "private");
    assert_eq!(
        f.check("DELETE", deletion, &url, json!({})).await,
        Err(DENIED)
    );
}

#[tokio::test]
async fn guarded_creation_commands_and_body_selectors_preserve_identity_and_history() {
    let f = Fixture::new().await;
    for (template, body) in [
        (
            "/chats",
            json!({"client_request_id":"new", "seed":{"mode":"agent"}}),
        ),
        ("/tasks", json!({"name":"My task"})),
    ] {
        assert_eq!(
            f.check("POST", template, template, body.clone()).await,
            Ok(())
        );
        for field in [
            "created_by",
            "parent_id",
            "root_chat_id",
            "task_meta",
            "grant",
        ] {
            let mut forged = body.clone();
            forged[field] = json!(OTHER);
            assert_eq!(
                f.check("POST", template, template, forged).await,
                Err(DENIED),
                "{template}: {field}"
            );
        }
    }
    f.grants.replace(f.id(), None).unwrap();
    assert_eq!(
        f.check(
            "POST",
            "/chats",
            "/chats",
            json!({"client_request_id":"new"})
        )
        .await,
        Err(DENIED)
    );
    assert_eq!(
        f.check("POST", "/tasks", "/tasks", json!({"name":"My task"}))
            .await,
        Err(DENIED)
    );
    f.live("destination", f.id().as_str(), None).await;
    f.save("source", Some(OTHER), None, None);
    f.save("child", Some(f.id().as_str()), Some("source"), None);
    let commands = "/chats/:chat_id/commands";
    let url = "/chats/destination/commands";
    let branch = json!({"type":"branch_from_chat", "source_chat_id":"child", "up_to_message_id":"last", "client_request_id":"br"});
    assert_eq!(
        f.check("POST", commands, url, branch.clone()).await,
        Err(DENIED)
    );
    for command in [
        json!({"type":"deliver_messages", "delivery":{"messages":[]}}),
        json!({"type":"restore_messages", "messages":[]}),
        json!({"type":"set_params", "patch":{"created_by":OTHER}}),
        json!({"type":"set_params", "patch":{"parent_id":"source"}}),
        json!({"type":"set_params", "patch":{"task_meta":{"task_id":"other", "role":"planner"}}}),
        json!({"type":"set_params_versioned", "mutation":{"patch":{"link_type":"branch"}}}),
        json!({"type":"open_chat", "seed":{"root_chat_id":"source"}}),
        json!({"type":"not_a_command"}),
    ] {
        assert_eq!(
            f.check("POST", commands, url, command.clone()).await,
            Err(DENIED),
            "{command}"
        );
    }
    assert_eq!(
        f.check(
            "POST",
            commands,
            "/chats/new-id/commands",
            json!({"type":"open_chat"})
        )
        .await,
        Err(DENIED)
    );
    assert!(f.app.chat.sessions.committed_session("new-id").is_none());
    assert_eq!(
        f.check(
            "POST",
            commands,
            url,
            json!({"type":"set_params", "patch":{"temperature":0.2}})
        )
        .await,
        Ok(())
    );
    let selected = selected(&["chat:source"]);
    for (template, data) in [
        ("/links", json!({"meta":{"chat_id":"child"}})),
        ("/trajectory/refresh-tools", json!({"chat_id":"child"})),
        ("/at-command-execute", json!({"chat_id":"child"})),
        ("/at-command-completion", json!({"chat_id":"child"})),
        ("/at-command-preview", json!({"meta":{"chat_id":"child"}})),
    ] {
        f.grants.replace(f.id(), None).unwrap();
        assert_eq!(
            f.check("POST", template, template, data.clone()).await,
            Err(DENIED),
            "{template}"
        );
        f.grants.replace(f.id(), Some(selected.clone())).unwrap();
        assert_eq!(
            f.check("POST", template, template, data).await,
            Ok(()),
            "{template}"
        );
    }
    assert_eq!(f.check("POST", commands, url, branch).await, Ok(()));
    let artifacts = "/artifacts/resolve";
    assert_eq!(
        f.check(
            "GET",
            artifacts,
            "/artifacts/resolve?chat_id=child&path=image.png",
            Value::Null
        )
        .await,
        Ok(())
    );
    f.grants.replace(f.id(), None).unwrap();
    for path in [
        "/artifacts/resolve?chat_id=child",
        "/artifacts/resolve?chat_id=child&chat_id=destination",
    ] {
        assert_eq!(
            f.check("GET", artifacts, path, Value::Null).await,
            Err(DENIED)
        );
    }
    assert_eq!(
        f.check(
            "GET",
            "/chats/:chat_id/history",
            "/chats/child/history?before=10",
            Value::Null
        )
        .await,
        Err(DENIED)
    );
    assert!(f.app.chat.sessions.committed_session("child").is_none());
    assert!(f.app.chat.sessions.committed_session("source").is_none());
}

#[tokio::test]
async fn editor_link_sends_nothing_after_access_to_the_chat_is_withdrawn() {
    use axum::extract::State;
    use axum::{Extension, Json};
    use hyper::body::HttpBody;

    let f = Fixture::new().await;
    f.save("shared", Some(OTHER), None, None);
    let granted = Some(selected(&["chat:shared"]));
    f.grants.replace(f.id(), granted).unwrap();
    let file = f.root.join("a.rs");
    fs::write(&file, "disk\n").unwrap();
    let request = crate::editor_link::LinkRequest {
        client: "Zed".into(),
        roots: vec![f.root.clone()],
        read: true,
        write: true,
    };
    let response = crate::editor_link::http::subscribe(
        State(f.app.clone()),
        axum::extract::Path("shared".into()),
        Extension(f.user.clone()),
        Json(request),
    )
    .await
    .unwrap();
    let mut events = response.into_body();
    let read = || {
        let gcx = f.app.gcx.clone();
        let read = crate::files_in_workspace::get_file_text_for_edit(gcx, &file);
        crate::editor_link::in_chat("shared".into(), read)
    };
    let requested = async {
        while let Some(chunk) = events.data().await {
            if String::from_utf8_lossy(&chunk.unwrap()).contains("read_text") {
                return true;
            }
        }
        false
    };
    tokio::select! {
        _ = read() => panic!("the editor has not answered"),
        requested = requested => assert!(requested),
    }

    f.grants.replace(f.id(), None).unwrap();
    let rest = async {
        let mut rest = Vec::new();
        while let Some(chunk) = events.data().await {
            rest.extend_from_slice(&chunk.unwrap());
        }
        String::from_utf8(rest).unwrap()
    };
    let (text, rest) = tokio::join!(read(), rest);
    assert_eq!(text.unwrap(), "disk\n");
    assert!(!rest.contains("a.rs"), "{rest}");
}

#[tokio::test]
async fn workspace_paths_and_git_selectors_stay_inside_non_private_project_files() {
    let f = Fixture::new().await;
    let normal = f.root.join("ordinary file.txt");
    fs::write(&normal, b"public").unwrap();
    let private = f.root.join(".refact/access.json");
    assert!(private.is_file());
    for template in ["/files/open", "/files/write", "/fullpath"] {
        assert_eq!(
            f.check("POST", template, template, json!({"path": normal}))
                .await,
            Ok(())
        );
        for path in [
            private.clone(),
            f.root.join("a/../ordinary file.txt"),
            f.root.parent().unwrap().join("config/accounts.json"),
        ] {
            assert_eq!(
                f.check("POST", template, template, json!({"path": path}))
                    .await,
                Err(DENIED),
                "{template}"
            );
        }
    }
    let read = "/files/read";
    let query = |path: &Path| {
        format!(
            "{read}?{}",
            url::form_urlencoded::Serializer::new(String::new())
                .append_pair("path", path.to_str().unwrap())
                .finish()
        )
    };
    assert_eq!(
        f.check("GET", read, &query(&normal), Value::Null).await,
        Ok(())
    );
    assert_eq!(
        f.check("GET", read, &query(&private), Value::Null).await,
        Err(DENIED)
    );
    assert_eq!(
        f.check(
            "POST",
            "/files/browse",
            "/files/browse",
            json!({"path": f.root})
        )
        .await,
        Ok(())
    );
    assert_eq!(
        f.check(
            "POST",
            "/files/browse",
            "/files/browse",
            json!({"path": f.root.join(".refact")})
        )
        .await,
        Err(DENIED)
    );
    fs::create_dir(f.root.join(".git")).unwrap();
    let file = "/git/file";
    assert_eq!(
        f.check(
            "GET",
            file,
            "/git/file?path=deleted.txt&rev=HEAD",
            Value::Null
        )
        .await,
        Ok(())
    );
    for query in [
        "path=.REFAct/access.json",
        "path=foo/%2Erefact/access.json",
        "path=..%2Foutside",
        "path=a&rev=HEAD%3A.refact",
        "path=a&path=b",
    ] {
        assert_eq!(
            f.check("GET", file, &format!("{file}?{query}"), Value::Null)
                .await,
            Err(DENIED),
            "{query}"
        );
    }
    for template in ["/git/stage", "/git/unstage"] {
        assert_eq!(
            f.check(
                "POST",
                template,
                template,
                json!({"root": f.root, "paths":["ordinary file.txt"]})
            )
            .await,
            Ok(())
        );
        assert_eq!(
            f.check(
                "POST",
                template,
                template,
                json!({"root": f.root, "paths":["ordinary file.txt", ".refact/access.json"]})
            )
            .await,
            Err(DENIED)
        );
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(f.root.join(".refact"), f.root.join("alias")).unwrap();
        fs::hard_link(&private, f.root.join("alias.txt")).unwrap();
        for relative in ["alias/access.json", "alias/missing", "alias.txt"] {
            assert!(!workspace::safe_git_path(&f.root, Path::new(relative)));
            assert_eq!(
                workspace::validate_path(&f.root, &f.root.join(relative)).await,
                Err(DENIED)
            );
        }
    }
}
