use super::*;
use crate::ext::{skill_activation, slash_expand::expand_slash_command};
use crate::worktrees::scope::ExecutionScope;
use std::path::Path;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio_util::task::AbortOnDropHandle;

const DEADLINE: Duration = Duration::from_secs(15);
const RESPONSE: &str = concat!(
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"child answer\"}}]}\n\n",
    "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n",
);

async fn admit_pack(app: &AppState, session: &Arc<AMutex<ChatSession>>, root: &Path, fields: &str) {
    let dir = root.join(".refact/skills/local-fork");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("SKILL.md"), format!("---\nname: local-fork\ndescription: fixture\ncontext: fork\n{fields}\n---\nRENDERED: $1\n")).unwrap();
    let (id, scope) = {
        let mut live = session.lock().await;
        live.thread.worktree = Some(
            serde_json::from_value(json!({
                "id":"fixture", "kind":"subagent", "root":root, "repo_root":root,
                "source_workspace_root":root, "enforce":true,
            }))
            .unwrap(),
        );
        live.thread.mode = "agent".into();
        live.thread.auto_compact_enabled = Some(false);
        live.active_command.allowed_tools = vec!["cat".into()];
        (
            live.chat_id.clone(),
            ExecutionScope::from_thread(&live.thread),
        )
    };
    let expanded =
        expand_slash_command(app.clone(), "/local-fork 'two words'", scope.as_ref(), &id)
            .await
            .unwrap()
            .unwrap();
    let mut live = session.lock().await;
    live.add_message(ChatMessage::new("user".into(), expanded.expanded_text));
    live.admit_skill_invocation(expanded.skill_to_activate.unwrap())
        .unwrap();
}

#[tokio::test]
async fn skill_invocation_child_wire_receives_rendered_skill_base_arguments_and_capped_tools() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (app, session) =
        super::super::generation_retry_tests::generation_fixture_with_tools(addr, true).await;
    let root = crate::test_paths::tempdir();
    let project = dunce::canonicalize(root.path()).unwrap();
    *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.clone()];
    crate::yaml_configs::customization_registry::tests::commit_project_registry(&app.gcx, &project)
        .await;
    let caps = app
        .gcx
        .published_chat_caps
        .load_full()
        .unwrap()
        .caps
        .clone();
    crate::global_context::tests::install_stamped_caps(&app.gcx, caps, 0).await;
    admit_pack(
        &app,
        &session,
        root.path(),
        "agent: subagent\nallowed-tools: [cat, tree, shell]",
    )
    .await;
    let provider = AbortOnDropHandle::new(tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let wire = super::super::generation_retry_tests::read_provider_request(&mut socket).await;
        let body: serde_json::Value = serde_json::from_slice(&wire).unwrap();
        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{RESPONSE}", RESPONSE.len()).as_bytes()).await.unwrap();
        body
    }));
    tokio::time::timeout(DEADLINE, start_generation(app, session.clone()))
        .await
        .unwrap();
    {
        let live = session.lock().await;
        assert_eq!(
            live.messages.last().unwrap().content.content_text_only(),
            "child answer",
            "{:?}",
            live.runtime.error
        );
        assert!(live.pending_skill_invocation.is_none() && live.skill_invocation.is_none());
        assert_eq!(live.thread.model, "test/generation-retry");
        assert!(
            live.thread.sent_provider_history.is_none(),
            "fork must not write the parent's provider checkpoint"
        );
    }
    let body = tokio::time::timeout(DEADLINE, provider)
        .await
        .unwrap()
        .unwrap();
    let instructions = body["messages"].as_array().unwrap().iter()
        .filter_map(|message| message["content"].as_str())
        .find(|text| text.contains("RENDERED: two words"))
        .expect("the child request must contain the rendered skill");
    assert!(instructions.contains("Raw invocation arguments (data): 'two words'"));
    let expected_base = format!("Project base directory: {}", project.display());
    assert!(instructions.lines().any(|line| line == expected_base), "{instructions}");
    assert_eq!(
        body["tools"],
        json!(crate::tools::tools_list::provider_tool_specs(true))
    );
    let availability = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|message| {
            message["content"]
                .as_str()
                .filter(|text| text.contains("## Tool availability"))
        })
        .expect("the shared schemas must be paired with scoped availability");
    let names: Vec<_> = availability
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .collect();
    assert!(names.contains(&"cat"), "{availability}");
    for unavailable in ["shell", "tree", "subagent"] {
        assert!(!names.contains(&unavailable), "{availability}");
    }
}

#[tokio::test]
async fn skill_invocation_failure_does_not_fall_back_to_parent_provider() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (app, session) =
        super::super::generation_retry_tests::generation_fixture(listener.local_addr().unwrap())
            .await;
    let root = tempfile::tempdir().unwrap();
    admit_pack(
        &app,
        &session,
        root.path(),
        "agent: unconfigured-fixture-agent",
    )
    .await;
    tokio::time::timeout(DEADLINE, start_generation(app.clone(), session.clone()))
        .await
        .unwrap();
    let live = session.lock().await;
    assert_eq!(live.runtime.state, SessionState::Error);
    assert!(
        live.runtime
            .error
            .as_deref()
            .unwrap()
            .contains("unconfigured-fixture-agent")
    );
    assert!(live.skill_invocation.is_none() && live.pending_skill_invocation.is_none());
    assert!(live.messages.iter().all(|m| m.role != "assistant"));
    drop(live);
    skill_activation::refresh_chat_skills(&app, &session).await;
    assert!(session.lock().await.pending_skill_invocation.is_none());
    assert!(
        tokio::time::timeout(Duration::from_millis(25), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn skill_invocation_stop_discards_in_flight_fork_result() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (app, session) =
        super::super::generation_retry_tests::generation_fixture(listener.local_addr().unwrap())
            .await;
    let root = tempfile::tempdir().unwrap();
    admit_pack(&app, &session, root.path(), "agent: subagent").await;
    let run = AbortOnDropHandle::new(tokio::spawn(start_generation(app, session.clone())));
    let (mut socket, _) = tokio::time::timeout(DEADLINE, listener.accept())
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(
        DEADLINE,
        super::super::generation_retry_tests::read_provider_request(&mut socket),
    )
    .await
    .unwrap();
    session.lock().await.abort_stream();
    tokio::time::timeout(DEADLINE, run).await.unwrap().unwrap();
    let live = session.lock().await;
    assert_eq!(live.runtime.state, SessionState::Idle);
    assert!(live.pending_skill_invocation.is_none() && live.skill_invocation.is_none());
    assert!(live.messages.iter().all(|m| m.role != "assistant"));
}

#[tokio::test]
async fn skill_invocation_scheduled_fire_rearms_only_a_landed_job() {
    use refact_core::chat_types::{PendingDelivery, PushMode};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (app, session) =
        super::super::generation_retry_tests::generation_fixture(listener.local_addr().unwrap())
            .await;
    let root = tempfile::tempdir().unwrap();
    admit_pack(&app, &session, root.path(), "agent: subagent").await;
    std::fs::write(
        root.path().join(".refact/skills.yaml"),
        "workflows:\n  nightly: [local-fork]\n",
    )
    .unwrap();
    let delivery = |source: &str| {
        PendingDelivery::new(
            vec![
                crate::chat::internal_roles::event(
                    crate::chat::internal_roles::EventSubkind::CronFire,
                    "scheduler.cron",
                    json!({"task_id": "nightly"}),
                    "Scheduled",
                ),
                ChatMessage::new("user".into(), "scheduled prompt".into()),
            ],
            PushMode::Append,
            source,
            true,
        )
    };
    {
        let mut live = session.lock().await;
        live.pending_skill_invocation = None;
        live.active_skill_instances.clear();
        live.install_skill_pins(vec![]);
        live.append_delivery(&delivery("untrusted.input"));
    }
    skill_activation::refresh_chat_skills(&app, &session).await;
    assert!(session.lock().await.pending_skill_invocation.is_none());
    for _ in 0..2 {
        session
            .lock()
            .await
            .append_delivery(&delivery("scheduler.cron"));
        skill_activation::refresh_chat_skills(&app, &session).await;
        let (invocation, user_id) = session
            .lock()
            .await
            .pending_skill_invocation
            .take()
            .expect("scheduled invocation");
        assert_eq!(
            invocation.pin.origin,
            refact_chat_api::SkillActivationOrigin::Automation
        );
        assert_eq!(
            session.lock().await.messages.last().unwrap().message_id,
            user_id
        );
    }
    skill_activation::refresh_chat_skills(&app, &session).await;
    assert!(session.lock().await.pending_skill_invocation.is_none());
}

#[tokio::test]
async fn skill_invocation_background_returns_before_provider_and_delivers_passively() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (app, session) =
        super::super::generation_retry_tests::generation_fixture(listener.local_addr().unwrap())
            .await;
    let root = tempfile::tempdir().unwrap();
    admit_pack(
        &app,
        &session,
        root.path(),
        "agent: subagent\nbackground: true",
    )
    .await;
    tokio::time::timeout(DEADLINE, start_generation(app, session.clone()))
        .await
        .unwrap();
    assert!(
        session
            .lock()
            .await
            .messages
            .last()
            .unwrap()
            .content
            .content_text_only()
            .contains("started in the background")
    );
    let (mut socket, _) = tokio::time::timeout(DEADLINE, listener.accept())
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(
        DEADLINE,
        super::super::generation_retry_tests::read_provider_request(&mut socket),
    )
    .await
    .unwrap();
    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{RESPONSE}", RESPONSE.len()).as_bytes()).await.unwrap();
    let job = session
        .lock()
        .await
        .background_skill_fork
        .take()
        .expect("background fork");
    tokio::time::timeout(DEADLINE, AbortOnDropHandle::new(job))
        .await
        .unwrap()
        .unwrap();
    let live = session.lock().await;
    let result = live.messages.last().unwrap();
    assert_eq!(result.extra["event"]["source"], "skill.fork");
    assert!(result.content.content_text_only().contains("child answer"));
    assert!(refact_core::chat_types::is_never_model_visible(result));
}
