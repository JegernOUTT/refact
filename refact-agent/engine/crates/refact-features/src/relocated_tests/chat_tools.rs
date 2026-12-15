//! `chat::tools` tests that dispatch review tools, relocated from `refact-lsp` with review.
use std::fs;
use std::sync::Arc;

use refact_lsp::chat::tools::{check_tools_confirmation, execute_tools, ExecuteToolsOptions};
use tokio::sync::Mutex as AMutex;

use crate::app_state::AppState;
use crate::call_validation::{ChatMessage, ChatToolCall};
use crate::chat::types::{ChatSession, SessionState, ThreadParams};

fn deterministic_tool_call(id: &str, name: &str) -> ChatToolCall {
    ChatToolCall {
        id: id.to_string(),
        index: None,
        function: crate::call_validation::ChatToolFunction {
            name: name.to_string(),
            arguments: "{}".to_string(),
        },
        tool_type: "function".to_string(),
        extra_content: None,
        started_at_ms: None,
        completed_at_ms: None,
    }
}

#[tokio::test]
async fn actual_dispatch_review_activation_keeps_live_scope_and_does_not_replay() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("repo");
    fs::create_dir(&source).unwrap();
    let oid = {
        let repo = git2::Repository::init(&source).unwrap();
        let mut tree = repo.treebuilder(None).unwrap();
        tree.insert(
            "tracked.txt",
            repo.blob(b"review input\n").unwrap(),
            0o100644,
        )
        .unwrap();
        let tree = repo.find_tree(tree.write().unwrap()).unwrap();
        let sig = git2::Signature::now("Review", "review@localhost").unwrap();
        let oid = repo
            .commit(Some("HEAD"), &sig, &sig, "fixture", &tree, &[])
            .unwrap();
        repo.checkout_head(None).unwrap();
        oid.to_string()
    };
    let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
        temp.path().join("cache"),
        temp.path().join("config"),
    )
    .await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![source.clone()];
    let base = AppState::from_gcx(gcx).await;
    let app = AppState {
        tool_registry: Arc::new(
            crate::app_state::AppToolRegistry::with_fixture_tool_factory(
                base.gcx.clone(),
                Arc::new(|| {
                    vec![Box::new(crate::tools::tool_review::ToolReview(
                        crate::tools::tool_review::ReviewToolKind::Open,
                    ))]
                }),
            ),
        ),
        ..base
    };
    let mut live = ChatSession::new("review-actual-dispatch".into());
    live.thread.model = "model".into();
    live.work_project_root = Some(source.clone());
    live.set_runtime_state(SessionState::ExecutingTools, None);
    let mut user = ChatMessage::new(
        "user".into(),
        "Review tracked.txt in this local comparison".into(),
    );
    user.message_id = "dispatch-review-user".into();
    live.add_message(user);
    let mut source_call = deterministic_tool_call("dispatch-source", "cat");
    source_call.function.arguments =
        serde_json::json!({"paths":source.join("tracked.txt")}).to_string();
    let mut source_invocation = ChatMessage::new("assistant".into(), String::new());
    source_invocation.tool_calls = Some(vec![source_call]);
    live.add_message(source_invocation);
    // Captured native IO fixture with actual file content.
    let mut source_result = ChatMessage::new(
        "tool".into(),
        fs::read_to_string(source.join("tracked.txt")).unwrap(),
    );
    source_result.tool_call_id = "dispatch-source".into();
    source_result.tool_failed = Some(false);
    live.add_message(source_result);
    let thread = live.thread.clone();
    let abort = live.abort_flag.clone();
    let session = Arc::new(AMutex::new(live));
    app.chat
        .sessions
        .write()
        .await
        .insert(thread.id.clone(), session.clone());
    let context = refact_lsp::chat::tools::build_tool_execution_context(
        app.clone(),
        4096,
        &[],
        &thread,
        Some(abort.clone()),
    )
    .await
    .unwrap();
    let mut call = deterministic_tool_call("review-activation", "review_open");
    call.function.arguments = serde_json::json!({
        "repository":session.lock().await.work_project_root,
        "base":oid,"head":oid
    })
    .to_string();

    let mut first = None;
    let mut first_attachment = None;
    for _ in 0..2 {
        call.id = format!("review-activation-{}", uuid::Uuid::new_v4());
        let mut invocation = ChatMessage::new("assistant".into(), String::new());
        invocation.tool_calls = Some(vec![call.clone()]);
        session.lock().await.add_message(invocation);
        let thread = session.lock().await.thread.clone();
        let (messages, corrections) = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            execute_tools(
                app.clone(),
                &[call.clone()],
                &[],
                &thread,
                "agent",
                None,
                ExecuteToolsOptions {
                    allowed_tools: vec!["review_open".into()],
                    execution_context: Some(context.clone()),
                    ..Default::default()
                },
            ),
        )
        .await
        .expect("scope writer must not wait for its own job lease");
        assert!(!corrections, "{messages:?}");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tool_call_id, call.id);
        assert_eq!(messages[0].tool_failed, Some(false), "{messages:?}");
        session.lock().await.add_message(messages[0].clone());
        assert!(!messages[0].extra.contains_key("tool_job"));
        assert_eq!(
            messages[0].extra["tool_execution_policy"]["foreground_reason"],
            "scope_writer"
        );
        let review_id = messages[0].extra["review"]["id"].as_str().unwrap();
        let candidate_id = messages[0].extra["review"]["candidate_id"]
            .as_str()
            .unwrap();
        assert!(!review_id.is_empty());
        assert!(!candidate_id.is_empty());
        let identity = (review_id.to_string(), candidate_id.to_string());
        if let Some(first) = &first {
            assert_eq!(first, &identity);
        } else {
            first = Some(identity);
        }
        let c = context.lock().await;
        assert!(Arc::ptr_eq(&c.abort_flag, &abort));
        let attached = session.lock().await.thread.worktree.clone().unwrap();
        assert_eq!(attached.kind, "review");
        assert_eq!(c.execution_scope_worktree(), Some(attached.clone()));
        if let Some(first) = &first_attachment {
            assert_eq!(first, &attached);
        } else {
            first_attachment = Some(attached);
        }
    }
    app.runtime.tool_jobs.shutdown().await;
}

/// Split from core's `git_project_file_mutations_do_not_ask`, which keeps the file mutations: a
/// command schedule asks whether or not the project is under git, a prompt schedule never does.
#[tokio::test]
async fn shell_schedule_asks_in_and_outside_git_projects() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
        dir.path().join("cache"),
        dir.path().join("config"),
    )
    .await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.clone()];
    let root = dunce::canonicalize(&project).unwrap();
    crate::yaml_configs::customization_registry::tests::commit_project_registry(&gcx, &root).await;
    let app = AppState::from_gcx(gcx).await;
    let thread = ThreadParams {
        id: "git-edit".into(),
        mode: "agent".into(),
        ..Default::default()
    };
    let calls = [
        ("prompt", "schedule", serde_json::json!({"action":"create","every":"1h","prompt":"check status"})),
        ("command", "schedule", serde_json::json!({"action":"create","every":"1h","command":"echo test"})),
    ].map(|(id, name, args)| -> ChatToolCall {
        serde_json::from_value(serde_json::json!({"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}})).unwrap()
    });
    for git in [false, true] {
        if git {
            git2::Repository::init(&project).unwrap();
        }
        let (asks, denials) = check_tools_confirmation(
            app.clone(),
            &calls,
            &[],
            &thread,
            None,
            "agent",
            None,
            &[],
            "test",
        )
        .await;
        assert!(denials.is_empty(), "{denials:?}");
        let actual: Vec<_> = asks.iter().map(|ask| ask.tool_call_id.as_str()).collect();
        let expected: &[&str] = &["command"];
        assert_eq!(actual, expected);
    }
}
