use std::fs;
use std::sync::Arc;

use refact_apps_core::{AppStore, StateScope};
use refact_auth_core::{AccountStore, AdministrationActor, ProjectId};
use refact_core::chat_types::{ChatContent, ChatMessage};
use serde_json::{json, Value};
use tokio::sync::Mutex;

use super::*;
use crate::chat::types::ChatSession;

struct Fixture {
    app: AppState,
    owner: RequestIdentity,
    visitor: RequestIdentity,
    temp: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Self {
        let temp = crate::test_paths::tempdir();
        let root = temp.path().join("project");
        fs::create_dir(&root).unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            temp.path().join("cache"),
            temp.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
        let accounts = Arc::new(AccountStore::new(gcx.config_dir.join("multiuser.json")).unwrap());
        accounts
            .bootstrap_first_admin("Alina", "fixture password")
            .unwrap();
        let project = ProjectId::parse("alpha").unwrap();
        let owner =
            RequestIdentity::for_test(accounts.clone(), root.clone(), project.clone(), true, None);
        let visitor = RequestIdentity::for_test(accounts, root, project, false, None);
        Self {
            app: AppState::from_gcx(gcx).await,
            owner,
            visitor,
            temp,
        }
    }

    fn root(&self) -> &Path {
        self.owner.root.as_deref().unwrap()
    }

    async fn issue(&self, target: Value) -> Result<Issued> {
        issue(
            &self.app,
            &self.owner,
            serde_json::from_value(target).unwrap(),
        )
        .await
    }

    async fn get(&self, link: &Issued) -> Result<Value> {
        let view = view(&self.app, &self.visitor, link.code.clone()).await?;
        Ok(serde_json::to_value(view).unwrap())
    }
}

#[tokio::test]
async fn saved_links_reopen_only_the_bound_ordinary_chat_and_never_store_raw_capabilities() {
    let f = Fixture::new().await;
    let dir = f.root().join(".refact/trajectories/alpha");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("alpha.json");
    let saved = |text: &str| {
        json!({"id":"alpha", "created_at":"2026-06-14T00:00:00Z", "messages":[
            {"role":"system", "content":"private instructions"},
            {"role":"assistant", "content":"before", "reasoning_content":"private reasoning"},
            {"role":"user", "message_id":"one", "author":{"id":"private-id", "name":"Nika", "at_ms":1200},
             "content":[{"m_type":"text", "m_content":text}, {"m_type":"image/png", "m_content":"attachment"},
                {"type":"text", "text":"private part", "_ui_only":true}]},
            {"role":"tool", "message_id":"two", "content":"tool secret"},
            {"role":"user", "message_id":"file", "content":[{"file_name":"confidential", "file_content":"private"}]},
            {"role":"assistant", "message_id":"report", "compression":{"kind":"llm_segment_summary"}, "content":"summary"},
            {"role":"assistant", "extra":{"_ui_only":true}, "content":"hidden"},
            {"role":"assistant", "content":"after", "thinking_blocks":["private reasoning"]}
        ]})
    };
    let write = |data: Value| fs::write(&path, serde_json::to_vec(&data).unwrap()).unwrap();
    write(saved("first"));
    let snapshot = f
        .issue(json!({"kind":"message","chatId":"alpha","id":"one"}))
        .await
        .unwrap();
    let link_files: Vec<_> = fs::read_dir(f.app.gcx.config_dir.join("public-links"))
        .unwrap()
        .collect();
    assert_eq!(link_files.len(), 1);
    let db_path = link_files[0].as_ref().unwrap().path();
    let bytes = fs::read(&db_path).unwrap();
    let record = snapshot.id.to_string();
    assert!(bytes.windows(record.len()).any(|w| w == record.as_bytes()));
    for secret in [
        snapshot.code.as_str(),
        "private-id",
        "before",
        "after",
        "tool secret",
        "private instructions",
    ] {
        assert!(!bytes.windows(secret.len()).any(|w| w == secret.as_bytes()));
    }
    let live = f
        .issue(json!({"kind":"message","chatId":"alpha","id":"one","mode":"live"}))
        .await
        .unwrap();
    let chat = f
        .issue(json!({"kind":"chat","id":"alpha","mode":"live"}))
        .await
        .unwrap();
    for id in ["two", "report", "file", "missing"] {
        assert_eq!(
            f.issue(json!({"kind":"message","chatId":"alpha","id":id}))
                .await
                .err(),
            Some(MISSING)
        );
    }
    write(saved("edited"));
    let user = |text: &str| json!({"role":"user","author":"Nika","atMs":1200,"text":text});
    assert_eq!(
        f.get(&snapshot).await.unwrap(),
        json!({"kind":"message","mode":"snapshot","messages":[user("first")]})
    );
    assert_eq!(
        f.get(&live).await.unwrap(),
        json!({"kind":"message","mode":"live","messages":[user("edited")]})
    );
    assert_eq!(
        f.get(&chat).await.unwrap(),
        json!({"kind":"chat","mode":"live","messages":[
            {"role":"assistant","text":"before"},user("edited"),{"role":"assistant","text":"after"}
        ]})
    );
    let mut edited = saved("first guarded edit");
    edited["messages"][2]["message_id"] = json!("one-v2");
    edited["messages"][2]["history_edit_root_id"] = json!("one");
    write(edited.clone());
    assert_eq!(
        f.get(&live).await.unwrap()["messages"],
        json!([user("first guarded edit")])
    );
    assert_eq!(
        f.get(&snapshot).await.unwrap()["messages"],
        json!([user("first")])
    );
    assert_eq!(
        f.issue(json!({"kind":"message","chatId":"alpha","id":"one"}))
            .await
            .err(),
        Some(MISSING)
    );
    let newer = f
        .issue(json!({"kind":"message","chatId":"alpha","id":"one-v2","mode":"live"}))
        .await
        .unwrap();
    edited["messages"][2]["message_id"] = json!("one-v3");
    edited["messages"][2]["content"] = json!("second guarded edit");
    write(edited.clone());
    for link in [&live, &newer] {
        assert_eq!(
            f.get(link).await.unwrap()["messages"],
            json!([user("second guarded edit")])
        );
    }
    edited["messages"][1]["history_edit_root_id"] = json!("one");
    edited["messages"][1]["message_id"] = json!("neighbor");
    write(edited);
    assert_eq!(f.get(&live).await, Err(MISSING));
    let mut unrelated = saved("different message at the same position");
    unrelated["messages"][2]["message_id"] = json!("unrelated");
    write(unrelated);
    assert_eq!(f.get(&newer).await, Err(MISSING));
    assert_eq!(f.get(&live).await, Err(MISSING));
    revoke(&f.app, &f.owner, newer.id).await.unwrap();
    let mut swapped = saved("other role");
    swapped["messages"][2]["role"] = json!("assistant");
    write(swapped);
    assert_eq!(f.get(&live).await, Err(MISSING));
    let mut duplicate = saved("edited");
    duplicate["messages"][1]["message_id"] = json!("one");
    write(duplicate);
    assert_eq!(f.get(&live).await, Err(MISSING));
    for (field, value) in [
        ("id", json!("wrong")),
        ("link_type", json!("internal:trace")),
        ("task_meta", json!({})),
        ("buddy_meta", json!({})),
        ("created_by", json!("0123456789abcdef0123456789abcdef")),
        ("created_at", json!("2026-09-04T00:00:00Z")),
    ] {
        let mut replacement = saved("other");
        replacement[field] = value;
        write(replacement);
        assert_eq!(f.get(&chat).await, Err(MISSING));
    }
    fs::remove_file(&path).unwrap();
    assert_eq!(f.get(&live).await, Err(MISSING));
    assert_eq!(
        f.get(&snapshot).await.unwrap()["messages"],
        json!([user("first")])
    );
    assert_eq!(list(&f.app, &f.owner).await.unwrap().len(), 3);
    let db = rusqlite::Connection::open(db_path).unwrap();
    assert_eq!(db.execute("UPDATE links SET material=replace(material,'first','tampered') WHERE id=?1 AND instr(material,'first')>0", [record]).unwrap(), 1);
    assert_eq!(f.get(&snapshot).await, Err(MISSING));
    for link in [live, chat, snapshot] {
        revoke(&f.app, &f.owner, link.id).await.unwrap();
        assert_eq!(f.get(&link).await, Err(MISSING));
    }
}

#[tokio::test]
async fn nested_links_preserve_visible_window_and_never_follow_a_redirected_location() {
    let f = Fixture::new().await;
    let base = f.root().join(".refact/trajectories");
    let dir = base.join("parent");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("branch.json");
    let messages: Vec<_> = (1..=260)
        .map(|n| json!({"message_id":n.to_string(), "role":"user","content":format!("turn {n}")}))
        .collect();
    let data = json!({"id":"branch", "parent_id":"parent", "root_chat_id":"parent", "link_type":"branch", "created_at":"2026-05-01T00:00:00Z", "messages":messages});
    fs::write(&path, serde_json::to_vec(&data).unwrap()).unwrap();
    let index = base.join("index.json");
    let point_to = |file_name: &str| {
        fs::write(
            &index,
            serde_json::to_vec(&json!({"entries":[{"id":"branch","file_name":file_name}]}))
                .unwrap(),
        )
        .unwrap()
    };
    let request = json!({"kind":"chat", "id":"branch", "mode":"live"});
    point_to("../branch.json");
    assert_eq!(f.issue(request.clone()).await.err(), Some(MISSING));
    point_to("parent/branch.json");
    let live = f.issue(request.clone()).await.unwrap();
    let early = f
        .issue(json!({"kind":"message", "chatId":"branch", "id":"2"}))
        .await
        .unwrap();
    assert_eq!(
        f.get(&early).await.unwrap()["messages"],
        json!([{"role":"user","text":"turn 2"}])
    );
    fs::remove_file(index).unwrap();
    let view = f.get(&live).await.unwrap();
    let rows = view["messages"].as_array().unwrap();
    assert_eq!(rows.len(), 256);
    assert_eq!(rows[0]["text"], "turn 5");
    assert_eq!(rows[255]["text"], "turn 260");
    fs::copy(&path, base.join("branch.json")).unwrap();
    assert_eq!(f.get(&live).await, Err(MISSING));
    fs::remove_file(base.join("branch.json")).unwrap();
    #[cfg(unix)]
    {
        let outside = f.temp.path().join("other.json");
        fs::rename(&path, &outside).unwrap();
        std::os::unix::fs::symlink(&outside, &path).unwrap();
        assert_eq!(f.get(&live).await, Err(MISSING));
        fs::remove_file(&path).unwrap();
        fs::hard_link(&outside, &path).unwrap();
        assert_eq!(f.get(&live).await, Err(MISSING));
    }
}

#[tokio::test]
async fn live_session_checks_project_incarnation_and_grant_after_waiting() {
    let f = Fixture::new().await;
    let mut session = ChatSession::new("active".into());
    session.work_project_root = Some(f.root().to_owned());
    session.messages.push(ChatMessage {
        message_id: "a".into(),
        ..ChatMessage::new("assistant".into(), "first".into())
    });
    let owner = Arc::new(Mutex::new(session));
    f.app
        .chat
        .sessions
        .write()
        .await
        .insert("active".into(), owner.clone());
    let target = json!({"kind":"message","chatId":"active","id":"a","mode":"live"});
    let link = f.issue(target.clone()).await.unwrap();
    let frozen = f.issue(json!({"kind":"chat","id":"active"})).await.unwrap();
    owner.lock().await.messages[0].content = ChatContent::SimpleText("second".into());
    assert_eq!(
        f.get(&frozen).await.unwrap()["messages"][0]["text"],
        "first"
    );
    assert_eq!(f.get(&link).await.unwrap()["messages"][0]["text"], "second");
    let mut other = f.visitor.clone();
    other.project = ProjectId::parse("other");
    assert_eq!(
        view(&f.app, &other, link.code.clone()).await.err(),
        Some(MISSING)
    );
    other = f.visitor.clone();
    other.root = Some(f.temp.path().join("other"));
    assert_eq!(
        view(&f.app, &other, link.code.clone()).await.err(),
        Some(MISSING)
    );
    assert_eq!(
        issue(
            &f.app,
            &f.visitor,
            serde_json::from_value(target.clone()).unwrap()
        )
        .await
        .err(),
        Some(StatusCode::FORBIDDEN)
    );
    owner.lock().await.work_project_root = other.root;
    assert_eq!(f.issue(target).await.err(), Some(MISSING));
    assert_eq!(f.get(&link).await, Err(MISSING));
    owner.lock().await.work_project_root = Some(f.root().to_owned());
    let mut locked = owner.lock().await;
    let before = Arc::strong_count(&owner);
    let pending = f.get(&link);
    tokio::pin!(pending);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while Arc::strong_count(&owner) == before {
            tokio::select! {
                biased;
                value = &mut pending => panic!("unexpected completed read: {value:?}"),
                _ = tokio::task::yield_now() => {}
            }
        }
    })
    .await
    .unwrap();
    revoke(&f.app, &f.owner, link.id).await.unwrap();
    locked.messages[0].content = ChatContent::SimpleText("written after revoke".into());
    drop(locked);
    assert_eq!(pending.await, Err(MISSING));
    assert_eq!(
        f.get(&frozen).await.unwrap()["messages"][0]["text"],
        "first"
    );
    f.owner
        .accounts
        .set_mode(
            AdministrationActor::VerifiedHostOwner,
            refact_auth_core::MultiUserMode::Off,
        )
        .unwrap();
    assert_eq!(f.get(&frozen).await, Err(MISSING));
}

#[tokio::test]
async fn transcript_links_use_latest_version_in_first_logical_slot() {
    async fn set_rows(
        f: &Fixture,
        id: &str,
        open: Option<&Mutex<ChatSession>>,
        rows: &[ChatMessage],
    ) {
        if let Some(open) = open {
            open.lock().await.messages = rows.to_vec();
        } else {
            let dir = f.root().join(".refact/trajectories");
            fs::create_dir_all(&dir).unwrap();
            let data = json!({"id":id, "created_at":"2026-06-14T00:00:00Z", "messages":rows});
            fs::write(
                dir.join(format!("{id}.json")),
                serde_json::to_vec(&data).unwrap(),
            )
            .unwrap();
        }
    }

    let f = Fixture::new().await;
    let mut session = ChatSession::new("open".into());
    session.work_project_root = Some(f.root().to_owned());
    let owner = Arc::new(Mutex::new(session));
    f.app
        .chat
        .sessions
        .write()
        .await
        .insert("open".into(), owner.clone());
    let row = |id: &str, role: &str, text: &str| ChatMessage {
        message_id: id.into(),
        ..ChatMessage::new(role.into(), text.into())
    };
    let selected_id = "turn-\"one";
    let user = |text: &str| json!({"role":"user", "text":text});
    let adjacent = user("different neighbouring user");
    let answer = json!({"role":"assistant", "text":"latest answer"});

    for (id, open) in [("saved", None), ("open", Some(owner.as_ref()))] {
        let mut rows = vec![
            row(selected_id, "user", "stale user"),
            row("neighbor", "user", "different neighbouring user"),
            row("answer", "assistant", "stale answer"),
            row(selected_id, "user", "latest user"),
            row("answer", "assistant", "latest answer"),
        ];
        set_rows(&f, id, open, &rows).await;
        let target = json!({"kind":"message", "chatId":id, "id":selected_id});
        let mut live_target = target.clone();
        live_target["mode"] = json!("live");
        let snapshot = f.issue(target.clone()).await.unwrap();
        let live = f.issue(live_target).await.unwrap();
        let chat_snapshot = f.issue(json!({"kind":"chat", "id":id})).await.unwrap();
        let chat_live = f
            .issue(json!({"kind":"chat", "id":id, "mode":"live"}))
            .await
            .unwrap();
        assert_eq!(
            f.get(&live).await.unwrap()["messages"],
            json!([user("latest user")])
        );
        assert_eq!(
            f.get(&chat_live).await.unwrap()["messages"],
            json!([user("latest user"), adjacent, answer])
        );

        rows.push(row(selected_id, "user", "newest user"));
        set_rows(&f, id, open, &rows).await;
        assert_eq!(
            f.get(&live).await.unwrap()["messages"],
            json!([user("newest user")])
        );
        assert_eq!(
            f.get(&chat_live).await.unwrap()["messages"],
            json!([user("newest user"), adjacent, answer])
        );
        assert_eq!(
            f.get(&snapshot).await.unwrap()["messages"],
            json!([user("latest user")])
        );
        assert_eq!(
            f.get(&chat_snapshot).await.unwrap()["messages"],
            json!([user("latest user"), adjacent, answer])
        );

        let mut hidden = row(selected_id, "user", "private latest version");
        hidden
            .extra
            .insert("extra".into(), json!({"_ui_only":true}));
        let mut changed = rows.clone();
        changed.push(hidden);
        set_rows(&f, id, open, &changed).await;
        assert_eq!(f.get(&live).await, Err(MISSING));
        assert_eq!(f.issue(target.clone()).await.err(), Some(MISSING));
        assert_eq!(
            f.get(&chat_live).await.unwrap()["messages"],
            json!([adjacent, answer])
        );

        let mut tool_conflict = row(selected_id, "user", "tool reply");
        tool_conflict.tool_call_id = "tool".into();
        let mut root_conflict = row(selected_id, "user", "different edit root");
        root_conflict
            .extra
            .insert("history_edit_root_id".into(), json!("elsewhere"));
        for conflict in [
            row(selected_id, "assistant", "different role"),
            tool_conflict,
            root_conflict,
        ] {
            let mut changed = rows.clone();
            changed.insert(1, conflict);
            set_rows(&f, id, open, &changed).await;
            assert_eq!(f.get(&live).await, Err(MISSING));
            assert_eq!(f.issue(target.clone()).await.err(), Some(MISSING));
            assert_eq!(
                f.get(&chat_live).await.unwrap()["messages"],
                json!([adjacent, answer])
            );
        }

        rows[1]
            .extra
            .insert("history_edit_root_id".into(), json!(selected_id));
        set_rows(&f, id, open, &rows).await;
        assert_eq!(f.get(&live).await, Err(MISSING));
        assert_eq!(
            f.get(&chat_live).await.unwrap()["messages"],
            json!([user("newest user"), adjacent, answer])
        );
    }
}

#[tokio::test]
async fn app_grants_pin_only_the_verified_published_inert_body() {
    let f = Fixture::new().await;
    let store = AppStore::open(f.root()).await.unwrap();
    let draft = store.create("score", "Scoreboard").await.unwrap();
    let target = json!({"kind":"app", "id":draft.manifest.app_id});
    assert_eq!(f.issue(target.clone()).await.err(), Some(MISSING));
    let html = br#"<!doctype html><html lang="en"><head><meta charset="utf-8"><title>private head</title></head><body><main class="not-public" id="dashboard"><!-- private note --><p>Score &lt; 5</p></main></body></html>"#;
    let safe = store
        .write_file("score", "ui/index.html", html.to_vec(), &draft.revision)
        .await
        .unwrap();
    store.publish("score", &safe.revision).await.unwrap();
    let changed = store
        .write_file(
            "score",
            "ui/index.html",
            b"<p>unpublished</p>".to_vec(),
            &safe.revision,
        )
        .await
        .unwrap();
    let grant = f.issue(target.clone()).await.unwrap();
    let expected =
        json!({"kind":"app", "title":"Scoreboard", "html":"<main><p>Score &lt; 5</p></main>"});
    assert_eq!(f.get(&grant).await.unwrap(), expected);
    assert_eq!(
        serde_json::to_value(view(&f.app, &f.owner, grant.code.clone()).await.unwrap()).unwrap(),
        expected
    );
    let mut latest = changed;
    for html in [
        "<script>void 0</script>",
        "<form></form>",
        "<meta http-equiv='refresh' content='1'>",
        "<img src='private'>",
        "<main onclick='x()'>action</main>",
        "<p style='display:none'>hidden</p>",
        "<a href='next'>go</a>",
        "<svg></svg>",
    ] {
        latest = store
            .write_file(
                "score",
                "ui/index.html",
                html.as_bytes().to_vec(),
                &latest.revision,
            )
            .await
            .unwrap();
        store.publish("score", &latest.revision).await.unwrap();
        assert_eq!(f.issue(target.clone()).await.err(), Some(UNSUPPORTED));
    }
    latest = store
        .write_file(
            "score",
            "ui/index.html",
            b"<p>new revision</p>".to_vec(),
            &latest.revision,
        )
        .await
        .unwrap();
    let manifest = serde_json::to_value(&latest.manifest).unwrap();
    for (field, declarations) in [
        ("permissions", json!([{"type":"chat_read"}])),
        ("actions", json!([{"action_id":"write","channel":"change"}])),
        (
            "sources",
            json!([{"source_id":"private","channel":"data","driver":{"type":"manual"}}]),
        ),
    ] {
        let mut active = manifest.clone();
        active[field] = declarations;
        latest = store
            .write_file(
                "score",
                "app.json",
                serde_json::to_vec(&active).unwrap(),
                &latest.revision,
            )
            .await
            .unwrap();
        store.publish("score", &latest.revision).await.unwrap();
        assert_eq!(f.issue(target.clone()).await.err(), Some(UNSUPPORTED));
    }
    assert_eq!(f.get(&grant).await.unwrap(), expected);
    assert_eq!(
        store
            .read_state("score", StateScope::Shared)
            .await
            .unwrap()
            .revision,
        0
    );
    assert!(!f.root().join(".refact/apps/score/.local/state").exists());
    assert_eq!(list(&f.app, &f.owner).await.unwrap().len(), 1);
    revoke(&f.app, &f.owner, grant.id).await.unwrap();
    assert_eq!(f.get(&grant).await, Err(MISSING));
}
