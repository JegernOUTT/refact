use std::path::{Path, PathBuf};

use super::fixture::{self, Fork};
use super::*;
use crate::chat::collaboration::types::{Actor, Reply, Thread};

const FORK: &str = "collab-run_abc-p0-t1";

fn links(body: &str) -> Vec<String> {
    linked_paths(body, FORK).into_iter().collect()
}

#[test]
fn links_are_decoded_exactly_like_the_gui_and_only_for_the_fork_itself() {
    assert_eq!(
        links("See [report](refact://artifact/collab-run_abc-p0-t1/report.html)."),
        ["report.html"]
    );
    assert_eq!(
        links("![c](refact://artifact/collab-run_abc-p0-t1/sub/my%20chart.png \"Chart\")"),
        ["sub/my chart.png"]
    );
    assert_eq!(
        links("<refact://artifact/collab-run_abc-p0-t1/raw name ü.txt>"),
        ["raw name ü.txt"]
    );
    assert_eq!(
        links("done: refact://artifact/collab-run_abc-p0-t1/out.txt."),
        ["out.txt", "out.txt."]
    );
    for body in [
        "[x](refact://artifact/other-chat/report.html)",
        "[x](refact://artifact/collab-run_abc-p0-t10/report.html)",
        "[x](refact://artifact/xcollab-run_abc-p0-t1/report.html)",
        "[x](refact://artifact/collab-run_abc-p0-t1/../secret)",
        "[x](refact://artifact/collab-run_abc-p0-t1/a/../b)",
        "[x](refact://artifact/collab-run_abc-p0-t1/%2e%2e/b)",
        "[x](refact://artifact/collab-run_abc-p0-t1/a%2Fb)",
        "[x](refact://artifact/collab-run_abc-p0-t1/a%5Cb)",
        "[x](refact://artifact/collab-run_abc-p0-t1/a%00b)",
        "[x](refact://artifact/collab-run_abc-p0-t1/C:foo)",
        "[x](refact://artifact/collab-run_abc-p0-t1/a//b)",
        "[x](refact://artifact/collab-run_abc-p0-t1/x.png?raw=1)",
        "[x](refact://artifact/collab-run_abc-p0-t1/x.png#top)",
        "[x](refact://artifact/collab-run_abc-p0-t1/%zz)",
        "[x](refact://artifact/collab-run_abc-p0-t1/%+f)",
        "[x](refact://artifact/collab-run_abc-p0-t1/%e9)",
        "[x](refact://artifact/collab-run_abc-p0-t1/)",
        "refact://artifact/collab-run_abc-p0-t1",
    ] {
        assert!(links(body).is_empty(), "{body}");
    }
    let long = format!("refact://artifact/{FORK}/{}", "x".repeat(1025));
    assert!(links(&long).is_empty());
    assert!(linked_paths("refact://artifact//x", "").is_empty());
}

#[test]
fn fork_identity_follows_the_runner_naming() {
    assert_eq!(fork_participant("collab-run_1-p2-t3"), Some(2));
    for id in [
        "chat-1",
        "collab--p0-t1",
        "collab-run-pX-t1",
        "collab-run-p0-t",
        "collab-r/x-p0-t1",
    ] {
        assert_eq!(fork_participant(id), None, "{id}");
    }
    assert!(fork_of_run("collab-run_1-p0-t1", "run_1"));
    assert!(fork_of_run("collab-run-1-x-p0-t9", "run:1/x"));
    assert!(!fork_of_run("collab-run_1-p0-t1", "run_2"));
    let long = "r".repeat(80);
    assert!(fork_of_run(
        &format!("collab-{}-p0-t1", "r".repeat(64)),
        &long
    ));
    assert_eq!(participant_id("run_1", 2), "collab:run_1:p2");
}

fn sha(text: &str) -> String {
    sha256_hex(text.as_bytes())
}

fn manifest(body: &str) -> Manifest {
    Manifest {
        version: MANIFEST_VERSION,
        fork_chat_id: FORK.into(),
        origin_chat_id: "chat-main".into(),
        run_id: "run_abc".into(),
        participant_id: "collab:run_abc:p0".into(),
        captures: vec![Capture {
            body_sha256: sha(body),
            captured_at_ms: 1,
            files: vec![CapturedFile {
                rel_path: "report.html".into(),
                sha256: sha("<p>hi</p>"),
                bytes: 9,
            }],
        }],
    }
}

#[test]
fn manifests_are_strictly_validated() {
    let good = manifest("body");
    assert!(good.valid(FORK));
    assert!(!good.valid("collab-run_abc-p1-t1"), "another participant");
    assert!(!good.valid("collab-run_xyz-p0-t1"), "another run");
    let bad: Vec<Box<dyn Fn(&mut Manifest)>> = vec![
        Box::new(|m| m.version = 2),
        Box::new(|m| m.origin_chat_id = "collab-other-p0-t1".into()),
        Box::new(|m| m.origin_chat_id = "../chat".into()),
        Box::new(|m| m.participant_id = "collab:run_abc:p1".into()),
        Box::new(|m| m.run_id = "run_xyz".into()),
        Box::new(|m| m.captures[0].body_sha256 = "ABC".into()),
        Box::new(|m| m.captures[0].files[0].rel_path = "../escape".into()),
        Box::new(|m| m.captures[0].files[0].rel_path = "/etc/passwd".into()),
        Box::new(|m| m.captures[0].files[0].sha256 = "0".repeat(63)),
        Box::new(|m| m.captures[0].files[0].bytes = MAX_FILE_BYTES + 1),
        Box::new(|m| {
            let file = m.captures[0].files[0].clone();
            m.captures[0].files.push(file);
        }),
        Box::new(|m| {
            let capture = m.captures[0].clone();
            m.captures = vec![capture; MAX_CAPTURES + 1];
        }),
    ];
    for (index, change) in bad.iter().enumerate() {
        let mut m = good.clone();
        change(&mut m);
        assert!(!m.valid(FORK), "case {index}");
    }
    let mut value = serde_json::to_value(&good).unwrap();
    value["origin"] = serde_json::json!("chat-evil");
    assert!(
        serde_json::from_value::<Manifest>(value).is_err(),
        "unknown fields"
    );
}

fn reply(id: &str, author: Actor, body: &str, ask: Option<bool>, run: &str) -> Reply {
    Reply {
        id: id.into(),
        author,
        body: body.into(),
        created_at_ms: 1,
        mentions: Vec::new(),
        ask,
        run_id: Some(run.into()),
    }
}

#[test]
fn only_the_participants_exact_committed_answer_authorizes() {
    let body = format!("Done: [r](refact://artifact/{FORK}/report.html)");
    let m = manifest(&body);
    let me = Actor::agent("collab:run_abc:p0", "model-a #1");
    let thread = |replies: Vec<Reply>| Thread {
        id: "thr".into(),
        message_id: "m1".into(),
        replies,
        ..Default::default()
    };
    let question = reply(
        "q",
        Actor::user("acc-alice", "alice"),
        &body,
        Some(true),
        "run_abc",
    );
    let forged_ask = reply("f", me.clone(), &body, Some(true), "run_abc");
    let other_author = reply(
        "o",
        Actor::agent("collab:run_abc:p1", "b"),
        &body,
        None,
        "run_abc",
    );
    let human = reply(
        "h",
        Actor::user("collab:run_abc:p0", "spoof"),
        &body,
        None,
        "run_abc",
    );
    let other_run = reply("r", me.clone(), &body, None, "run_xyz");
    let edited = reply("e", me.clone(), &format!("{body} "), None, "run_abc");
    let none = thread(vec![
        question,
        forged_ask,
        other_author,
        human,
        other_run,
        edited,
    ]);
    assert!(authorized_reply(&m, &none, FORK, "report.html").is_none());
    let answer = reply("a", me, &body, None, "run_abc");
    let mut found = none.clone();
    found.replies.push(answer);
    let (reply, capture) = authorized_reply(&m, &found, FORK, "report.html").unwrap();
    assert_eq!(reply.id, "a");
    assert_eq!(capture.files[0].rel_path, "report.html");
    assert!(authorized_reply(&m, &found, FORK, "other.html").is_none());
    assert!(authorized_reply(&m, &found, "collab-run_abc-p0-t2", "report.html").is_none());
}

fn source(fork: &str) -> Source {
    Source {
        origin_chat_id: "chat-main".into(),
        run_id: "run_abc".into(),
        participant_id: "collab:run_abc:p0".into(),
        fork_chat_id: fork.into(),
    }
}

fn scratch(root: &Path, fork: &str) -> PathBuf {
    let artifacts = root.join("scratch/python").join(fork).join("artifacts");
    std::fs::create_dir_all(artifacts.join("sub")).unwrap();
    std::fs::write(artifacts.join("report.html"), "<p>hi</p>").unwrap();
    std::fs::write(artifacts.join("sub/chart.png"), [137u8, 80, 78, 71]).unwrap();
    std::fs::write(artifacts.join("scratch.txt"), "never linked").unwrap();
    std::fs::write(root.join("secret.txt"), "outside").unwrap();
    artifacts
}

fn published_files(dir: &Path) -> Vec<String> {
    let mut names = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        for entry in std::fs::read_dir(next).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                stack.push(entry.path());
            } else {
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    names.sort();
    names
}

#[tokio::test]
async fn capture_preserves_only_linked_plain_files_without_naming_host_paths() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("project/.refact");
    let artifacts = scratch(temp.path(), FORK);
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(temp.path().join("secret.txt"), artifacts.join("link.txt"))
            .unwrap();
        std::fs::hard_link(temp.path().join("secret.txt"), artifacts.join("hard.txt")).unwrap();
        std::os::unix::fs::symlink(temp.path(), artifacts.join("dir")).unwrap();
    }
    let body = format!(
        "[a](refact://artifact/{FORK}/report.html) ![b](refact://artifact/{FORK}/sub/chart.png) \
         [c](refact://artifact/{FORK}/link.txt) [d](refact://artifact/{FORK}/hard.txt) \
         [e](refact://artifact/{FORK}/dir/secret.txt) [f](refact://artifact/{FORK}/missing.txt) \
         [g](refact://artifact/other-chat/report.html)"
    );
    let linked = linked_paths(&body, FORK);
    let error = capture_into(&base, &artifacts, &source(FORK), &body, &linked)
        .await
        .unwrap_err();
    assert!(error.contains("missing.txt: not found"), "{error}");
    assert!(!error.contains(&*temp.path().to_string_lossy()), "{error}");
    #[cfg(unix)]
    {
        for refused in ["link.txt", "hard.txt", "dir/secret.txt"] {
            assert!(error.contains(&format!("{refused}: ")), "{error}");
        }
    }
    let dir = base.join("collaboration/published").join(FORK);
    let manifest = read_manifest(&dir, FORK).await.unwrap().unwrap();
    assert_eq!(manifest.captures.len(), 1);
    let capture = &manifest.captures[0];
    assert_eq!(capture.body_sha256, sha256_hex(body.as_bytes()));
    let kept: Vec<_> = capture.files.iter().map(|f| f.rel_path.as_str()).collect();
    assert_eq!(kept, ["report.html", "sub/chart.png"]);
    assert_eq!(
        published_files(&dir),
        ["chart.png", "manifest.json", "report.html"]
    );
    let blob = dir
        .join("blobs")
        .join(sha256_hex(b"<p>hi</p>"))
        .join("report.html");
    assert_eq!(std::fs::read(&blob).unwrap(), b"<p>hi</p>");

    // The scratch file changes later; the preserved copy and the manifest do not.
    std::fs::write(artifacts.join("report.html"), "<p>changed</p>").unwrap();
    assert_eq!(std::fs::read(&blob).unwrap(), b"<p>hi</p>");
    let again = capture_into(&base, &artifacts, &source(FORK), "other body", &linked).await;
    assert!(again.is_err());
    let manifest = read_manifest(&dir, FORK).await.unwrap().unwrap();
    assert_eq!(
        manifest.captures.len(),
        2,
        "each exact body keeps its own capture"
    );
    assert_eq!(
        manifest.captures[0].files[0].sha256,
        sha256_hex(b"<p>hi</p>")
    );

    let mut stranger = source(FORK);
    stranger.run_id = "run_xyz".into();
    let error = capture_into(&base, &artifacts, &stranger, &body, &linked)
        .await
        .unwrap_err();
    assert!(error.contains("another run"), "{error}");
}

#[cfg(unix)]
#[tokio::test]
async fn linked_storage_folders_and_damaged_manifests_are_refused() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("project/.refact");
    let artifacts = scratch(temp.path(), FORK);
    let body = format!("[a](refact://artifact/{FORK}/report.html)");
    let linked = linked_paths(&body, FORK);
    let elsewhere = temp.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::create_dir_all(base.join("collaboration")).unwrap();
    std::os::unix::fs::symlink(&elsewhere, base.join("collaboration/published")).unwrap();
    let error = capture_into(&base, &artifacts, &source(FORK), &body, &linked)
        .await
        .unwrap_err();
    assert_eq!(error, STORAGE);
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    assert!(real_dirs(&base, &[STORE_DIR, PUBLISHED_DIR, FORK], false)
        .await
        .is_err());

    std::fs::remove_file(base.join("collaboration/published")).unwrap();
    capture_into(&base, &artifacts, &source(FORK), &body, &linked)
        .await
        .unwrap();
    let dir = base.join("collaboration/published").join(FORK);
    let manifest = dir.join(MANIFEST_FILE);
    let good = std::fs::read(&manifest).unwrap();

    std::fs::remove_file(&manifest).unwrap();
    std::fs::write(elsewhere.join("m.json"), &good).unwrap();
    std::os::unix::fs::symlink(elsewhere.join("m.json"), &manifest).unwrap();
    assert_eq!(read_manifest(&dir, FORK).await.unwrap_err(), DAMAGED);

    std::fs::remove_file(&manifest).unwrap();
    std::fs::write(&manifest, b"{not json").unwrap();
    assert_eq!(read_manifest(&dir, FORK).await.unwrap_err(), DAMAGED);
    let error = capture_into(&base, &artifacts, &source(FORK), &body, &linked)
        .await
        .unwrap_err();
    assert_eq!(error, DAMAGED);

    std::fs::write(&manifest, &good).unwrap();
    let mut value: serde_json::Value = serde_json::from_slice(&good).unwrap();
    value["origin_chat_id"] = serde_json::json!("chat-other");
    value["participant_id"] = serde_json::json!("collab:run_abc:p1");
    std::fs::write(&manifest, serde_json::to_vec(&value).unwrap()).unwrap();
    assert_eq!(read_manifest(&dir, FORK).await.unwrap_err(), DAMAGED);
    std::fs::write(&manifest, &good).unwrap();
    assert!(read_manifest(&dir, FORK).await.unwrap().is_some());

    let blob_dir = dir.join("blobs").join(sha256_hex(b"<p>hi</p>"));
    let file = manifest_file(&good);
    assert!(blob(&dir, &file, 1).await.is_ok());
    std::fs::remove_file(blob_dir.join("report.html")).unwrap();
    std::os::unix::fs::symlink(temp.path().join("secret.txt"), blob_dir.join("report.html"))
        .unwrap();
    assert_eq!(blob(&dir, &file, 1).await.unwrap_err(), DAMAGED);
    std::fs::remove_file(blob_dir.join("report.html")).unwrap();
    std::fs::hard_link(temp.path().join("secret.txt"), blob_dir.join("report.html")).unwrap();
    assert_eq!(blob(&dir, &file, 1).await.unwrap_err(), DAMAGED);
    std::fs::remove_dir_all(&blob_dir).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &blob_dir).unwrap();
    std::fs::write(elsewhere.join("report.html"), "<p>hi</p>").unwrap();
    assert_eq!(blob(&dir, &file, 1).await.unwrap_err(), DAMAGED);
}

#[cfg(unix)]
fn manifest_file(json: &[u8]) -> CapturedFile {
    let manifest: Manifest = serde_json::from_slice(json).unwrap();
    manifest.captures[0].files[0].clone()
}

async fn app_with_project(temp: &Path) -> (AppState, PathBuf) {
    let project = temp.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let root = dunce::canonicalize(project).unwrap();
    let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
        temp.join("cache"),
        temp.join("config"),
    )
    .await;
    gcx.documents_state
        .workspace_folders
        .lock()
        .unwrap()
        .push(root.clone());
    (AppState::from_gcx(gcx).await, root)
}

async fn asked(app: &AppState, temp: &Path) -> Fork {
    let alice = Actor::user("acc-alice", "alice");
    let fork = fixture::ask(app, "chat-main", &alice, &temp.join("scratch"))
        .await
        .unwrap();
    std::fs::write(fork.artifacts.join("report.html"), "<p>hi</p>").unwrap();
    std::fs::write(fork.artifacts.join("scratch.txt"), "draft").unwrap();
    fork
}

fn answer(fork: &Fork) -> String {
    let id = &fork.fork_chat_id;
    format!(
        "See [r](refact://artifact/{id}/report.html) and [m](refact://artifact/{id}/missing.txt)"
    )
}

#[tokio::test]
async fn committed_answers_resolve_durably_and_nothing_else_does() {
    let temp = tempfile::tempdir().unwrap();
    let (app, root) = app_with_project(temp.path()).await;
    let fork = asked(&app, temp.path()).await;
    let id = fork.fork_chat_id.as_str();
    let body = answer(&fork);
    let error = fork.capture(&app, &body).await.unwrap_err();
    assert!(error.contains("missing.txt: not found"), "{error}");
    // Captured but not committed (the turn may still fail or be cancelled): nothing.
    assert_eq!(origin_chat(&app, id, "report.html").await.unwrap(), None);
    // Forged authors and edited bodies never unlock it.
    fork.publish(&app, "collab:other:p0", &body).await.unwrap();
    fork.publish(&app, &fork.participant_id, &format!("{body}!"))
        .await
        .unwrap();
    assert_eq!(origin_chat(&app, id, "report.html").await.unwrap(), None);

    let reply_id = fork
        .publish(&app, &fork.participant_id, &body)
        .await
        .unwrap();
    assert_eq!(
        origin_chat(&app, id, "report.html")
            .await
            .unwrap()
            .as_deref(),
        Some("chat-main")
    );
    let found = resolve(&app, id, "report.html").await.unwrap().unwrap();
    assert_eq!(found.reply_id, reply_id);
    assert_eq!(found.run_id, fork.run.id);
    let file = found.file.unwrap();
    assert_eq!(file.bytes, 9);
    assert_eq!(file.sha256, sha256_hex(b"<p>hi</p>"));
    assert!(file
        .path
        .starts_with(root.join(".refact/collaboration/published").join(id)));
    let missing = resolve(&app, id, "missing.txt").await.unwrap().unwrap();
    assert_eq!(missing.file, None, "linked but never preserved");
    for path in [
        "scratch.txt",
        "../report.html",
        "/report.html",
        "",
        "sub/../report.html",
    ] {
        assert_eq!(origin_chat(&app, id, path).await.unwrap(), None, "{path:?}");
    }
    let other_turn = format!("{}2", id.trim_end_matches('1'));
    assert_eq!(
        origin_chat(&app, &other_turn, "report.html").await.unwrap(),
        None
    );
    assert_eq!(
        origin_chat(&app, "chat-main", "report.html").await.unwrap(),
        None
    );

    // The scratch workspace disappears and the engine restarts: the copy still serves.
    std::fs::remove_dir_all(&fork.artifacts).unwrap();
    let (restarted, _) = app_with_project(temp.path()).await;
    let found = resolve(&restarted, id, "report.html")
        .await
        .unwrap()
        .unwrap();
    let file = found.file.unwrap();
    let read = read_regular_file(&file.path, MAX_FILE_BYTES).await.unwrap();
    assert_eq!(read.bytes, b"<p>hi</p>");

    // A cancelled turn captured nothing it can expose, before or after the stop.
    let stopped = asked(&app, temp.path()).await;
    let stopped_body = answer(&stopped);
    let _ = stopped.capture(&app, &stopped_body).await;
    stopped.cancel(&app).await.unwrap();
    assert!(stopped
        .publish(&app, &stopped.participant_id, &stopped_body)
        .await
        .is_err());
    let stopped_id = stopped.fork_chat_id.as_str();
    assert_eq!(
        origin_chat(&app, stopped_id, "report.html").await.unwrap(),
        None
    );
}

const OTHER: &str = "11111111111111111111111111111111";

fn save_chat(root: &Path, id: &str, owner: &str) {
    let dir = root.join(".refact/trajectories");
    std::fs::create_dir_all(&dir).unwrap();
    let data = serde_json::json!({"id": id, "title": format!("Title {id}"), "created_by": owner,
        "model": "test", "mode": "agent", "tool_use": "agent", "messages": [],
        "created_at": "2025-01-01T00:00:00Z", "updated_at": "2025-01-01T00:00:00Z"});
    std::fs::write(
        dir.join(format!("{id}.json")),
        serde_json::to_vec(&data).unwrap(),
    )
    .unwrap();
}

fn selected(keys: &[&str]) -> refact_runtime_api::resource_access::Grant {
    refact_runtime_api::resource_access::Grant::Selected {
        keys: keys.iter().map(|key| key.parse().unwrap()).collect(),
    }
}

async fn member(
    root: &Path,
    config: &Path,
) -> (
    crate::http::multiuser::RequestIdentity,
    crate::event_bus_core::grant_store::GrantStore,
) {
    use refact_auth_core::{AccountStore, InviteAccess, InviteExpiry, InviteRole, ProjectId};
    let (root, auth) = (root.to_path_buf(), config.join("accounts.json"));
    tokio::task::spawn_blocking(move || {
        let accounts = std::sync::Arc::new(AccountStore::new(auth).unwrap());
        let project = ProjectId::parse("test-project").unwrap();
        let grants = crate::event_bus_core::grant_store::GrantStore::new(&root).unwrap();
        let password = "temporary fixture passphrase";
        accounts.bootstrap_first_admin("Alice", password).unwrap();
        let now = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let role = InviteRole::User(InviteAccess::Selected {
            keys: Default::default(),
        });
        let invite = accounts
            .issue_invite(&project, role, 1, InviteExpiry::OneDay, now)
            .unwrap();
        let accepted =
            crate::event_bus_core::project_access::ProjectAccess::new(&accounts, &project, &grants)
                .accept_invite(invite.code().as_str(), "Bob", password, now)
                .unwrap();
        let user = crate::http::multiuser::RequestIdentity::for_test(
            accounts,
            root,
            project,
            false,
            Some(accepted.session().token().as_str()),
        );
        (user, grants)
    })
    .await
    .unwrap()
}

async fn guard(
    app: &AppState,
    user: &crate::http::multiuser::RequestIdentity,
    uri: &str,
) -> Result<(), axum::http::StatusCode> {
    let mut request = axum::http::Request::builder()
        .method("GET")
        .uri(uri)
        .body(axum::body::Body::empty())
        .unwrap();
    crate::http::resource_guard::authorize_request(app, user, "/artifacts/resolve", &mut request)
        .await
}

#[tokio::test]
async fn the_guard_admits_exactly_the_current_readers_of_the_answering_chat() {
    use axum::http::StatusCode;
    use refact_runtime_api::caller::Caller;
    let temp = tempfile::tempdir().unwrap();
    let (app, root) = app_with_project(temp.path()).await;
    let (user, grants) = member(&root, &temp.path().join("config")).await;
    let Caller::Account(account) = &user.caller else {
        panic!("expected an account")
    };
    let bob = account.id.clone();
    save_chat(&root, "chat-main", OTHER);
    save_chat(&root, "chat-bob", bob.as_str());
    let fork = asked(&app, temp.path()).await;
    let body = answer(&fork);
    let _ = fork.capture(&app, &body).await;
    let pending = asked(&app, temp.path()).await;
    let _ = pending.capture(&app, &answer(&pending)).await;
    fork.publish(&app, &fork.participant_id, &body)
        .await
        .unwrap();
    let id = fork.fork_chat_id.as_str();
    let uri = |path: &str| format!("/v1/artifacts/resolve?chat_id={id}&path={path}&preview=true");

    // Bob can open his own chat, not the one the answer was published in.
    assert_eq!(
        guard(
            &app,
            &user,
            &format!("{}&origin_chat_id=chat-bob", uri("report.html"))
        )
        .await,
        Err(StatusCode::FORBIDDEN)
    );
    // Granted after publication: a future member reads it, every request re-judged.
    grants
        .replace(&bob, Some(selected(&["chat:chat-main"])))
        .unwrap();
    assert_eq!(guard(&app, &user, &uri("report.html")).await, Ok(()));
    assert_eq!(guard(&app, &user, &uri("missing.txt")).await, Ok(()));
    for denied in [
        uri("scratch.txt"),
        uri("..%2Freport.html"),
        format!("/v1/artifacts/resolve?chat_id={id}"),
        format!(
            "/v1/artifacts/resolve?chat_id={}&path=report.html",
            pending.fork_chat_id
        ),
    ] {
        assert_eq!(
            guard(&app, &user, &denied).await,
            Err(StatusCode::FORBIDDEN),
            "{denied}"
        );
    }
    // Regular chats keep their own ACL.
    assert_eq!(
        guard(
            &app,
            &user,
            "/v1/artifacts/resolve?chat_id=chat-main&path=x.png"
        )
        .await,
        Ok(())
    );
    // Revoked: the artifact disappears with the chat.
    grants.replace(&bob, Some(selected(&[]))).unwrap();
    assert_eq!(
        guard(&app, &user, &uri("report.html")).await,
        Err(StatusCode::FORBIDDEN)
    );
}
