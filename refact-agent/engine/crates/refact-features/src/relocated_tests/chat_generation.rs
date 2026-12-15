//! `chat::generation` tests that need a real review binding, relocated from `refact-lsp` with
//! review. They drive core's generation through the helpers it exports for tests.
use std::sync::Arc;

use refact_lsp::chat::generation_test_support::{
    run_workflow_first_iteration, workflow_test_provider, write_fake_workflow,
};
use refact_lsp::chat::prepare::{prepare_chat_passthrough, ChatPrepareOptions, PrepareOutcome};
use refact_lsp::chat::{
    append_prepared_context, gather_review_context, prepare_review_context_at_boundary,
};
use refact_lsp::scratchpad_abstract::HasTokenizerAndEot;

use crate::call_validation::{ChatContent, ChatMessage, ChatMeta, SamplingParameters};
use crate::chat::types::SessionState;

#[tokio::test]
async fn review_context_resume_skips_failing_lookup() {
    let (_temp, app, session, _ccx, _) =
        crate::review::context::tests::review_bound_test_session().await;
    let chat_id = {
        let mut live = session.lock().await;
        let root = live.work_project_root.as_ref().expect("source root");
        std::fs::write(
            root.join(".refact/reviews/reviews.sqlite"),
            b"invalid sqlite fixture",
        )
        .expect("invalidate lookup fixture");
        live.review_readiness_resume_nonce = Some("resume".into());
        live.chat_id.clone()
    };
    assert!(gather_review_context(&app, &session, &chat_id)
        .await
        .is_err());
    let before = serde_json::to_value(&session.lock().await.messages).expect("frontier");
    prepare_review_context_at_boundary(&app, &session, &chat_id)
        .await
        .expect("resume must not perform failing lookup");
    assert_eq!(
        serde_json::to_value(&session.lock().await.messages).expect("frontier"),
        before
    );
}

#[tokio::test]
async fn skill_activation_builtin_review_precedes_first_provider_request() {
    use crate::yaml_configs::customization_registry::tests::commit_project_registry;
    use crate::yaml_configs::mode_scope::{committed_mode_config, ModeScope, ScopeBinding};

    let (temp, app, session, _ccx, _) =
        crate::review::context::tests::review_bound_test_session().await;
    let root = dunce::canonicalize(temp.path().join("repo")).unwrap();
    write_fake_workflow(&root, "refact-workflow-review");
    commit_project_registry(&app.gcx, &root).await;
    {
        let chat_id = session.lock().await.chat_id.clone();
        let sessions = app.chat.sessions.read().await;
        assert!(Arc::ptr_eq(
            sessions.get(&chat_id).expect("fixture session registered"),
            &session,
        ));
    }
    let provider = workflow_test_provider(&app, true).await;
    let binding = {
        let mut live = session.lock().await;
        assert_eq!(live.work_project_root.as_deref(), Some(root.as_path()));
        live.messages.insert(
            0,
            ChatMessage {
                role: "user".to_string(),
                content: ChatContent::SimpleText("Review the change".to_string()),
                ..Default::default()
            },
        );
        live.thread.model = "test/review-iteration".into();
        live.thread.mode = "review".into();
        live.thread.title = "Review iteration".into();
        live.thread.is_title_generated = true;
        live.thread.auto_compact_enabled = Some(false);
        live.set_runtime_state(SessionState::Idle, None);
        ScopeBinding::of(&live)
    };
    let scope = binding.resolve(&app.gcx);
    assert_eq!(scope, ModeScope::Project(root));
    assert!(
        committed_mode_config(&app.gcx, &scope, "review", Some("test/review-iteration"))
            .await
            .is_some(),
        "fixture Review mode is not committed for {scope:?}"
    );
    let request = run_workflow_first_iteration(&app, &session, provider).await;
    assert_eq!(
        request
            .matches("You run a code review beside a visual Review workspace")
            .count(),
        1
    );
    assert!(!request.contains("# Review workflow"));
    assert!(!request.contains("FAKE WORKFLOW"));
    assert!(request.contains("builtin:capability:refact-python-code-mode"));
    assert!(request.contains("builtin:capability:refact-review"));
    assert!(!request.contains("### Reading Code Mode results"));
    assert!(!request.contains("## Active skill:"));
    let live = session.lock().await;
    let context_index = live
        .messages
        .iter()
        .position(|message| {
            message
                .extra
                .get("event")
                .is_some_and(|event| event["source"] == "review.context")
        })
        .expect("context delivered by caller");
    let assistant_index = live
        .messages
        .iter()
        .position(|message| {
            message.role == "assistant" && message.content.content_text_only() == "done"
        })
        .expect("generated assistant");
    assert!(context_index < assistant_index);
    assert_eq!(live.messages[0].role, "system");
    assert_eq!(
        live.thread.primary_skill(),
        Some("builtin:workflow:refact-workflow-review")
    );
    let notices: Vec<_> = live
        .messages
        .iter()
        .filter(|message| refact_chat_api::skill_notice::is_skill_update(message))
        .collect();
    assert_eq!(notices.len(), 1);
    let notice = notices[0].content.content_text_only();
    assert!(notice.contains("## Available skills"));
    assert!(!notice.contains("builtin:workflow:refact-workflow-review"));
    assert!(!notice.contains("## Active skill:"));
}

#[tokio::test]
async fn review_context_real_binding_gathers_and_prepare_preserves_positions() {
    let (_temp, app, session, ccx, receipt) =
        crate::review::context::tests::review_bound_test_session().await;
    let user_index = {
        let mut live = session.lock().await;
        live.messages.insert(
            0,
            ChatMessage::new("system".into(), "Review preamble".into()),
        );
        let index = live.messages.len();
        live.messages
            .push(ChatMessage::new("user".into(), "Review the change".into()));
        index
    };
    let chat_id = session.lock().await.chat_id.clone();
    let initial_len = session.lock().await.messages.len();
    prepare_review_context_at_boundary(&app, &session, &chat_id)
        .await
        .expect("first context");
    let first_id = {
        let locked = session.lock().await;
        assert_eq!(locked.messages.len(), initial_len + 1);
        let context = locked.messages.last().expect("tail context");
        assert_eq!(context.extra["event"]["source"], "review.context");
        context.message_id.clone()
    };
    prepare_review_context_at_boundary(&app, &session, &chat_id)
        .await
        .expect("unchanged context");
    assert_eq!(session.lock().await.messages.len(), initial_len + 1);
    let root = session
        .lock()
        .await
        .work_project_root
        .clone()
        .expect("source root");
    crate::review::chat_bridge::activity(
        root,
        &receipt.review,
        crate::review::chat_bridge::ActivityRequest {
            candidate_id: receipt.candidate_id,
            action: "select".into(),
            path: Some("tracked".into()),
            side: Some(refact_review_core::Side::Head),
            start_line: Some(1),
            end_line: Some(1),
            object_id: None,
            request_key: "selection".into(),
        },
    )
    .await
    .expect("selection");
    prepare_review_context_at_boundary(&app, &session, &chat_id)
        .await
        .expect("changed context");
    {
        let locked = session.lock().await;
        assert_eq!(locked.messages.len(), initial_len + 2);
        assert_eq!(locked.messages[initial_len].message_id, first_id);
        assert_eq!(
            locked.messages.last().expect("selection context").extra["event"]["payload"]
                ["selection"]["path"],
            "tracked"
        );
    }
    let model_id = "test/review-context";
    let model = Arc::new(crate::caps::ChatModelRecord {
        base: crate::caps::BaseModelRecord {
            id: model_id.into(),
            name: model_id.into(),
            tokenizer: "fake".into(),
            n_ctx: 8192,
            ..Default::default()
        },
        ..Default::default()
    });
    let mut caps = crate::caps::CodeAssistantCaps::default();
    caps.chat_models.insert(model_id.into(), model.clone());
    {
        crate::global_context::tests::install_stamped_caps(
            &app.gcx,
            Arc::new(caps),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_secs(),
        )
        .await;
    }
    let tokenizer = refact_lsp::tokens::cached_tokenizer(app.gcx.clone(), &model.base)
        .await
        .expect("tokenizer");
    let t = HasTokenizerAndEot::new(tokenizer);
    let (messages, thread) = {
        let locked = session.lock().await;
        (
            refact_core::active_context::active_context(&locked.messages)
                .expect("context")
                .messages,
            locked.thread.clone(),
        )
    };
    let context_positions = |messages: &[ChatMessage]| {
        messages
            .iter()
            .enumerate()
            .filter(|(_, message)| {
                message
                    .extra
                    .get("event")
                    .is_some_and(|event| event["source"] == "review.context")
            })
            .map(|(index, message)| (index, message.message_id.clone()))
            .collect::<Vec<_>>()
    };
    let expected = context_positions(&messages);
    assert_eq!(expected.len(), 2);
    let meta = ChatMeta {
        chat_id: chat_id.clone(),
        chat_mode: "agent".into(),
        chat_remote: false,
        current_config_file: String::new(),
        context_tokens_cap: Some(8192),
        include_project_info: false,
        request_attempt_id: "prepare-context".into(),
        worktree: thread.worktree.clone(),
    };
    let options = ChatPrepareOptions {
        prepend_system_prompt: false,
        allow_at_commands: false,
        allow_tool_prerun: false,
        ..Default::default()
    };
    let mut parameters = SamplingParameters {
        max_new_tokens: 1024,
        ..Default::default()
    };
    let mut prepared = prepare_chat_passthrough(
        app.gcx.clone(),
        ccx.clone(),
        &t,
        messages.clone(),
        &thread,
        model_id,
        "agent",
        vec![],
        &meta,
        &mut parameters,
        &options,
    )
    .await
    .expect("preparation");
    if let PrepareOutcome::Pending {
        receipt,
        turn_nonce,
    } = prepared
    {
        crate::review::readiness::wait_for_readiness(&app, &chat_id, &receipt, &turn_nonce)
            .await
            .expect("readiness");
        prepared = prepare_chat_passthrough(
            app.gcx.clone(),
            ccx.clone(),
            &t,
            messages.clone(),
            &thread,
            model_id,
            "agent",
            vec![],
            &meta,
            &mut parameters,
            &options,
        )
        .await
        .expect("admitted preparation");
    }
    let PrepareOutcome::Ready(prepared) = prepared else {
        panic!("readiness must admit once");
    };
    assert_eq!(context_positions(&prepared.llm_request.messages), expected);

    assert!(ccx.lock().await.at_commands.contains_key("@file"));
    let persisted = serde_json::to_value(&session.lock().await.messages).unwrap();
    let mut with_file = messages.clone();
    with_file[user_index].content =
        crate::call_validation::ChatContent::SimpleText("Review the change @file tracked".into());
    let expected_events = serde_json::to_value(&with_file[initial_len..]).unwrap();
    let mut file_meta = meta.clone();
    file_meta.request_attempt_id = "prepare-context-at-file".into();
    let file_options = ChatPrepareOptions {
        append_only_history: true,
        allow_at_commands: true,
        ..options
    };
    let mut prepared = prepare_chat_passthrough(
        app.gcx.clone(),
        ccx.clone(),
        &t,
        with_file.clone(),
        &thread,
        model_id,
        "agent",
        vec![],
        &file_meta,
        &mut parameters,
        &file_options,
    )
    .await
    .expect("preparation expands file before review context");
    if let PrepareOutcome::Pending {
        receipt,
        turn_nonce,
    } = prepared
    {
        crate::review::readiness::wait_for_readiness(&app, &chat_id, &receipt, &turn_nonce)
            .await
            .expect("file context readiness");
        prepared = prepare_chat_passthrough(
            app.gcx.clone(),
            ccx,
            &t,
            with_file,
            &thread,
            model_id,
            "agent",
            vec![],
            &file_meta,
            &mut parameters,
            &file_options,
        )
        .await
        .expect("admitted file context preparation");
    }
    let PrepareOutcome::Ready(prepared) = prepared else {
        panic!("file context readiness must admit once");
    };
    let sent = &prepared.llm_request.messages;
    let files = sent
        .iter()
        .find(|message| message.role == "context_file")
        .expect("expanded file context");
    let crate::call_validation::ChatContent::ContextFiles(files) = &files.content else {
        panic!("structured file context");
    };
    assert_eq!(files.len(), 1);
    assert!(std::path::Path::new(&files[0].file_name).ends_with("tracked"));
    assert_eq!(files[0].file_content, "   1 | original\n");
    assert_eq!((files[0].line1, files[0].line2), (1, 1));
    let user = sent
        .iter()
        .find(|message| message.role == "user")
        .expect("user");
    assert_eq!(
        user.content.content_text_only(),
        "Review the change @file tracked"
    );
    let last = sent.last().unwrap();
    assert_eq!(last.role, "context_file");
    assert_eq!(
        serde_json::to_value(&sent[initial_len..sent.len() - 1]).unwrap(),
        expected_events
    );
    let mut saved = session.lock().await;
    assert_eq!(serde_json::to_value(&saved.messages).unwrap(), persisted);
    let prior = saved.messages.len();
    append_prepared_context(&mut saved, &prepared.rag_results);
    assert_eq!(
        serde_json::to_value(&saved.messages[..prior]).unwrap(),
        persisted
    );
    assert_eq!(saved.messages.len(), prior + 1);
    assert_eq!(saved.messages[prior].content, last.content);
}
