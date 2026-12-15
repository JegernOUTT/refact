//! Buddy's preamble tests: how the turn preparation path renders a running Buddy's pulse and
//! persona, and a companion chat's recovery policy. Buddy lives in `refact-buddy`, above this
//! crate, so `refact-buddy`'s tests run these bodies with a real Buddy service through
//! [`PreambleBuddy`]; core's own preamble tests (`preamble_install_tests.rs`) share the helpers.

use super::*;
use crate::yaml_configs::customization_registry::invalidate_customization_caches;
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tokio_util::task::AbortOnDropHandle;

use crate::chat::preamble_install_fixture::{
    commit_registry, fixture, new_session, project, provider_with_responses, publish, register,
    write_mode, Provider, GOVERNED_MODE, GOVERNING_PROMPT, TIMEOUT,
};

/// What these tests need from Buddy itself; `refact-buddy`'s tests implement it with a real
/// Buddy service.
#[async_trait::async_trait]
pub trait PreambleBuddy: Send + Sync {
    /// Runs a Buddy service for the project at `root`, with `state` or the default state.
    async fn install(
        &self,
        app: &AppState,
        root: PathBuf,
        state: Option<refact_buddy_core::types::BuddyState>,
    );

    /// Keeps the running Buddy service busy until the returned guard drops.
    async fn hold(&self, app: &AppState) -> Box<dyn std::any::Any + Send>;

    /// The id of the companion chat of the chat `source_id`.
    async fn companion(&self, app: AppState, source_id: &str) -> String;
}

pub(super) const FOREIGN_PROMPT: &str = "FOREIGN-PROMPT-27aa another project's rules";

pub(super) const PROJECT_MEMORY: &str = "PROJECT-MEMORY-41c2 prefer small focused commits";

pub(super) const PERSONA_TEXT: &str = "Personality voice:";

/// A loopback provider that records every request and answers it with "done".
pub(super) async fn provider(app: &AppState, name: &str) -> Provider {
    provider_with(app, name, false).await
}

/// `provider`, whose model is offered the chat's tools when `supports_tools`.
pub(super) async fn provider_with(app: &AppState, name: &str, supports_tools: bool) -> Provider {
    provider_with_responses(app, name, supports_tools, None).await
}

pub(super) async fn seed_project_memory(app: &AppState, workspace: &Path) {
    let path = workspace.join(".refact/knowledge/fixture-lesson.md");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, PROJECT_MEMORY).unwrap();
    app.gcx.knowledge_index.lock().await.add_from_frontmatter(
        path,
        &crate::knowledge_graph::kg_structs::KnowledgeFrontmatter {
            title: Some("Fixture lesson".into()),
            tags: vec!["lesson".into()],
            status: Some("pinned".into()),
            ..Default::default()
        },
        Some(PROJECT_MEMORY),
    );
}

/// A chat in `root` whose prompt "hello" is appended without a pinned Send.
pub(super) async fn chat(
    app: &AppState,
    id: &str,
    mode: &str,
    model: &str,
    include_project_info: bool,
    root: Option<&Path>,
) -> Arc<AMutex<ChatSession>> {
    let mut session = new_session(id, mode, model, include_project_info, root);
    session.add_message(ChatMessage::new("user".into(), "hello".into()));
    register(app, session).await
}

/// The queued Send path after the prompt is appended: preparation, then generation.
pub(super) fn send(
    app: &AppState,
    session: &Arc<AMutex<ChatSession>>,
) -> futures::future::BoxFuture<'static, ()> {
    let (app, session) = (app.clone(), session.clone());
    Box::pin(async move {
        let enrichment = prepare_session_preamble_and_knowledge(app.clone(), session.clone()).await;
        start_generation_with_enrichment(app, session, enrichment).await;
    })
}

pub(super) async fn spawn_turn(
    app: &AppState,
    session: &Arc<AMutex<ChatSession>>,
) -> AbortOnDropHandle<()> {
    AbortOnDropHandle::new(tokio::spawn(send(app, session)))
}

pub(super) async fn finish(turn: AbortOnDropHandle<()>) {
    tokio::time::timeout(TIMEOUT, turn)
        .await
        .expect("turn did not finish")
        .unwrap();
}

pub(super) fn text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// The provider request's messages as (role, text).
pub(super) fn transcript(request: &Value) -> Vec<(String, String)> {
    request["messages"]
        .as_array()
        .expect("provider request without messages")
        .iter()
        .map(|message| {
            (
                message["role"].as_str().unwrap_or_default().to_owned(),
                text(&message["content"]),
            )
        })
        .collect()
}

pub(super) fn governing_system_prompt(request: &Value) -> String {
    let first = &request["messages"][0];
    assert_eq!(
        first["role"], "system",
        "the provider request carries no governing system prompt: {request}"
    );
    text(&first["content"])
}

pub(super) fn assert_base_system_prompt(request: &Value) {
    assert_eq!(
        governing_system_prompt(request),
        crate::chat::prompts::BASE_SYSTEM_PROMPT
    );
    assert_eq!(
        transcript(request)
            .iter()
            .filter(|(role, _)| role == "system")
            .count(),
        1,
        "{request}"
    );
}

pub(super) fn wire_context(request: &Value, context_role: &str) -> String {
    transcript(request)
        .into_iter()
        .filter_map(|(role, text)| (role == context_role).then_some(text))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn assert_runtime_instruction(request: &Value, governing: &str) {
    assert_base_system_prompt(request);
    assert!(
        wire_context(request, "user").contains(governing),
        "{request}"
    );
}

pub(super) fn available_names(request: &Value) -> HashSet<String> {
    assert_base_system_prompt(request);
    let context = wire_context(request, "user");
    context
        .lines()
        .find_map(|line| line.strip_prefix("Available tools: "))
        .and_then(|line| line.strip_suffix('.'))
        .unwrap_or_else(|| panic!("missing named tool availability in {request}"))
        .split(", ")
        .map(str::to_owned)
        .collect()
}

pub(super) fn without_availability(request: &Value) -> Vec<(String, String)> {
    transcript(request)
        .into_iter()
        .filter(|(role, text)| !(role == "user" && text.starts_with("## Tool availability\n")))
        .collect()
}

/// Two open projects: `a` (first, the published fresh-chat scope) and `b`, defining the same
/// mode with opposite prompts and rules. The catalog lists `cat` and `tree` from `a`.
pub(super) async fn two_projects_cold_b() -> (tempfile::TempDir, AppState, PathBuf, PathBuf) {
    let (temp, app, a) = fixture().await;
    let b = project(&temp, "project-b");
    *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![a.clone(), b.clone()];
    write_mode(
        &a,
        GOVERNED_MODE,
        FOREIGN_PROMPT,
        &[("cat", "deny"), ("tree", "auto")],
    );
    write_mode(
        &b,
        GOVERNED_MODE,
        GOVERNING_PROMPT,
        &[("cat", "ask"), ("tree", "deny")],
    );
    // Publish A without touching B's customization cache: the cold-scope test
    // holds B's first registry load and expects an immediate refusal.
    commit_registry(&app, &a).await;
    crate::client_state::refresh::publish_current_modes_for_test(&app.gcx).await;
    (temp, app, a, b)
}

pub(super) async fn two_projects() -> (tempfile::TempDir, AppState, PathBuf, PathBuf) {
    let (temp, app, a, b) = two_projects_cold_b().await;
    commit_registry(&app, &b).await;
    (temp, app, a, b)
}

pub(super) fn mode_context(request: &Value) -> String {
    assert_base_system_prompt(request);
    let messages = without_availability(request);
    assert_eq!(
        messages
            .iter()
            .map(|(role, _)| role.as_str())
            .collect::<Vec<_>>(),
        ["system", "user", "user"],
        "{request}"
    );
    assert_eq!(messages[2].1, "hello", "{request}");
    messages[1].1.clone()
}

pub(super) async fn check_interrupted_chat_recovery(companion_of: Option<&dyn PreambleBuddy>) {
    let companion = companion_of.is_some();
    let (_temp, app, workspace) = fixture().await;
    write_mode(&workspace, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    publish(&app).await;
    let (responses, rx) = tokio::sync::mpsc::unbounded_channel();
    let mut provider = provider_with_responses(&app, "interrupted-chat", true, Some(rx)).await;
    let session = if let Some(buddy) = companion_of {
        let source = chat(
            &app,
            "interrupted-chat-source",
            GOVERNED_MODE,
            &provider.model_id,
            false,
            Some(&workspace),
        )
        .await;
        source.lock().await.add_message(ChatMessage::new(
            "assistant".into(),
            "PRIVATE-SOURCE-EXCERPT".into(),
        ));
        let id = buddy
            .companion(app.clone(), "interrupted-chat-source")
            .await;
        let session = crate::chat::get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions,
            &id,
        )
        .await
        .unwrap();
        let mut live = session.lock().await;
        live.thread.model = provider.model_id.clone();
        live.add_message(ChatMessage::new("user".into(), "hello".into()));
        drop(live);
        session
    } else {
        chat(
            &app,
            "interrupted-chat",
            GOVERNED_MODE,
            &provider.model_id,
            false,
            Some(&workspace),
        )
        .await
    };
    {
        let caps = instant_settings::published_caps(&app.gcx).await.unwrap();
        let mut live = session.lock().await;
        live.thread.recovery_policy = Some(refact_core::recovery::RecoveryPolicyOverrides {
            mode: Some(refact_core::recovery::RecoveryMode::Off),
            max_retries: Some(2),
            delay_ms: Some(0),
            total_timeout_ms: Some(60_000),
        });
        let mut pin = instant_settings::SendPin::admit(&live, "interrupted-chat-send");
        pin.refresh_before_preparation(&live, Ok(caps));
        assert_eq!(pin.settings.model_id, live.thread.model);
        live.attach_send_dispatch(pin);
    }
    let reply = |body: &str| {
        format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    )
    };
    let turn = spawn_turn(&app, &session).await;
    let original = provider.next_request("original reply").await;
    assert!(transcript(&original)
        .iter()
        .any(|(role, text)| role == "user" && text == "hello"));
    if companion {
        assert!(
            original.to_string().contains("PRIVATE-SOURCE-EXCERPT"),
            "{original}"
        );
    }
    responses.send(reply("data: {\"choices\":[]}\n\n")).unwrap();
    drop(responses);
    finish(turn).await;
    let live = session.lock().await;
    assert_eq!(provider.connections.load(Ordering::SeqCst), 1);
    let recovery = live.runtime.recovery.as_ref().expect("missing recovery");
    assert_eq!(
        recovery.state,
        refact_core::recovery::RecoveryState::NeedsAction
    );
    assert_eq!(recovery.retries_used, 0);
    assert!(recovery.latest_error.is_retryable);
    assert!(!live.runtime.paused);
    assert!(live.draft_message.is_none());
    let error = live.messages.last().unwrap();
    assert_eq!(error.role, "error");
    assert_eq!(error.extra["recovery_operation_id"], recovery.operation_id);
    assert!(refact_core::chat_types::is_never_model_visible(error));
    assert!(!live
        .messages
        .iter()
        .any(|m| matches!(m.role.as_str(), "assistant" | "tool")));
    assert!(live.recovery_status(&app.gcx).notice_id.is_none());
}

/// A chat's governing prompt in `mode`. With `hold`, the Buddy service is busy from before the
/// turn starts: for that long, or (`ZERO`) until the request was sent, so a persona in that
/// request came from the cache and not from the service.
async fn persona_prompt(
    buddy: &dyn PreambleBuddy,
    app: &AppState,
    provider: &mut Provider,
    id: &str,
    mode: &str,
    root: &Path,
    hold: Option<std::time::Duration>,
) -> String {
    let session = chat(app, id, mode, &provider.model_id, false, Some(root)).await;
    let held = match hold {
        Some(_) => Some(buddy.hold(app).await),
        None => None,
    };
    let turn = spawn_turn(app, &session).await;
    let request = match (hold, held) {
        (Some(release_after), Some(held)) if !release_after.is_zero() => {
            tokio::time::sleep(release_after).await;
            drop(held);
            provider.next_request(id).await
        }
        (_, held) => {
            let request = provider.next_request(id).await;
            drop(held);
            request
        }
    };
    finish(turn).await;
    mode_context(&request)
}

pub async fn companion_with_retries_off_sends_no_follow_up(buddy: &dyn PreambleBuddy) {
    check_interrupted_chat_recovery(Some(buddy)).await;
}

pub async fn buddy_pulse_never_waits_for_an_index_writer(buddy: &dyn PreambleBuddy) {
    let (_temp, app, workspace) = fixture().await;
    write_mode(&workspace, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    publish(&app).await;
    seed_project_memory(&app, &workspace).await;
    buddy.install(&app, workspace.clone(), None).await;
    let mut provider = provider(&app, "buddy-pulse").await;
    let warm = chat(
        &app,
        "buddy-pulse-warm",
        GOVERNED_MODE,
        &provider.model_id,
        true,
        Some(&workspace),
    )
    .await;
    let turn = spawn_turn(&app, &warm).await;
    let payload = provider
        .next_request("a send that builds the pulse")
        .await
        .to_string();
    assert!(payload.contains("PROJECT LESSONS"), "{payload}");
    finish(turn).await;

    let writer = app.gcx.knowledge_index.lock().await;
    let held = chat(
        &app,
        "buddy-pulse-held",
        GOVERNED_MODE,
        &provider.model_id,
        true,
        Some(&workspace),
    )
    .await;
    let turn = spawn_turn(&app, &held).await;
    let request = provider
        .next_request("a send while an index writer is held")
        .await;
    let payload = request.to_string();
    assert_runtime_instruction(&request, GOVERNING_PROMPT);
    assert!(
        payload.contains("PROJECT LESSONS"),
        "the last pulse was not reused: {payload}"
    );
    drop(writer);
    finish(turn).await;
}

pub async fn buddy_persona_never_waits_for_the_buddy_service(buddy: &dyn PreambleBuddy) {
    let (_temp, app, workspace) = fixture().await;
    write_mode(
        &workspace,
        "persona_fixture",
        "PERSONA-PROMPT-c4e1 %BUDDY_PERSONALITY%",
        &[],
    );
    publish(&app).await;
    buddy.install(&app, workspace.clone(), None).await;
    let mut provider = provider(&app, "buddy-persona").await;
    let warm = persona_prompt(
        buddy,
        &app,
        &mut provider,
        "buddy-persona-warm",
        "persona_fixture",
        &workspace,
        None,
    )
    .await;
    assert!(warm.contains(PERSONA_TEXT), "{warm}");
    // Busy afterwards: the persona rendered for this project and mode is served at once.
    let busy = persona_prompt(
        buddy,
        &app,
        &mut provider,
        "buddy-persona",
        "persona_fixture",
        &workspace,
        Some(std::time::Duration::ZERO),
    )
    .await;
    assert!(busy.contains("PERSONA-PROMPT-c4e1"), "{busy}");
    assert!(
        busy.contains(PERSONA_TEXT),
        "a busy service dropped the persona: {busy}"
    );
}

pub async fn cold_buddy_persona_never_waits_and_a_later_send_can_render_it(
    buddy: &dyn PreambleBuddy,
) {
    let (temp, app, workspace) = fixture().await;
    let foreign_root = project(&temp, "cold-persona-foreign");
    let mode = "cold_persona_fixture";
    write_mode(&workspace, mode, "COLD-PERSONA %BUDDY_PERSONALITY%", &[]);
    write_mode(
        &foreign_root,
        mode,
        "FOREIGN-COLD-PERSONA %BUDDY_PERSONALITY%",
        &[],
    );
    commit_registry(&app, &foreign_root).await;
    publish(&app).await;
    let mut provider = provider(&app, "cold-persona").await;

    let mut foreign = refact_buddy_core::state::default_buddy_state();
    foreign.personality.prompt = "FOREIGN-COLD-PERSONA-VOICE".into();
    buddy
        .install(&app, foreign_root.clone(), Some(foreign))
        .await;
    let foreign = persona_prompt(
        buddy,
        &app,
        &mut provider,
        "cold-persona-foreign",
        mode,
        &foreign_root,
        None,
    )
    .await;
    assert!(foreign.contains("FOREIGN-COLD-PERSONA-VOICE"), "{foreign}");

    // The first home Send must not take the old cold-path lock, even though the service already
    // contains its persona and a foreign project's same-mode persona has been committed.
    buddy.install(&app, workspace.clone(), None).await;
    let first = chat(
        &app,
        "cold-persona-first",
        mode,
        &provider.model_id,
        false,
        Some(&workspace),
    )
    .await;
    let held = buddy.hold(&app).await;
    let turn = spawn_turn(&app, &first).await;
    let request = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        provider.next_request("a first Send while the cold Buddy service is still locked"),
    )
    .await
    .expect("cold first Send waited on live Buddy");
    let prompt = mode_context(&request);
    assert_eq!(
        prompt.trim(),
        "COLD-PERSONA",
        "cold Send borrowed a persona: {prompt}"
    );
    drop(held);
    finish(turn).await;

    let available = persona_prompt(
        buddy,
        &app,
        &mut provider,
        "cold-persona-later",
        mode,
        &workspace,
        None,
    )
    .await;
    assert!(
        available.contains(PERSONA_TEXT),
        "cold miss became permanent: {available}"
    );
    assert!(
        !available.contains("FOREIGN-COLD-PERSONA-VOICE"),
        "{available}"
    );
}

pub async fn a_buddy_of_another_project_never_lends_its_persona(buddy: &dyn PreambleBuddy) {
    let (_temp, app, a, b) = two_projects().await;
    write_mode(
        &b,
        "foreign_persona_fixture",
        "B-PERSONA %BUDDY_PERSONALITY%",
        &[],
    );
    invalidate_customization_caches(&app.gcx, false);
    commit_registry(&app, &b).await;
    publish(&app).await;
    buddy.install(&app, a.clone(), None).await;
    crate::chat::prompts::clear_buddy_persona_cache_for_tests();
    let mut provider = provider(&app, "foreign-persona").await;
    let prompt = persona_prompt(
        buddy,
        &app,
        &mut provider,
        "foreign-persona",
        "foreign_persona_fixture",
        &b,
        None,
    )
    .await;
    assert!(prompt.contains("B-PERSONA"), "{prompt}");
    assert!(
        !prompt.contains(PERSONA_TEXT),
        "project A's Buddy persona governed a B chat: {prompt}"
    );
}

pub async fn stateless_child_provider_uses_its_parent_scope_not_the_active_project(
    buddy: &dyn PreambleBuddy,
) {
    const MODE: &str = "scoped_wire_child_mode";
    const SUBAGENT: &str = "scoped_wire_child_tool";
    const B_MEMORY: &str = "WIRE-B-MEMORY-1028";
    let (temp, app, a) = fixture().await;
    let b = project(&temp, "wire-project-b");
    // Both projects can send through mandatory Python, but A remains the fresh-chat scope.
    *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![a.clone(), b.clone()];
    let mut provider = provider_with(&app, "stateless-child-scope", true).await;
    for (root, marker, tokens) in [(&a, "WIRE-A", 613), (&b, "WIRE-B", 731)] {
        let mode = write_mode(
            root,
            MODE,
            &format!("{marker}-SYSTEM %BUDDY_PERSONALITY%"),
            &[],
        );
        if root == &b {
            let yaml = std::fs::read_to_string(&mode)
                .unwrap()
                .replace("[cat, tree]", &format!("[cat, tree, {SUBAGENT}]"));
            std::fs::write(mode, yaml).unwrap();
        }
        let subagents = root.join(".refact/subagents");
        std::fs::create_dir_all(&subagents).unwrap();
        std::fs::write(
            subagents.join(format!("{SUBAGENT}.yaml")),
            format!("schema_version: 1\nid: {SUBAGENT}\ndescription: {marker}-TOOL\nexpose_as_tool: true\nsubchat:\n  model: {}\n  n_ctx: 32768\n  max_new_tokens: {tokens}\n", provider.model_id),
        ).unwrap();
    }
    publish(&app).await;
    commit_registry(&app, &b).await;

    seed_project_memory(&app, &a).await;
    let b_card = b.join(".refact/knowledge/wire-b.md");
    std::fs::create_dir_all(b_card.parent().unwrap()).unwrap();
    std::fs::write(&b_card, B_MEMORY).unwrap();
    app.gcx.knowledge_index.lock().await.add_from_frontmatter(
        b_card,
        &crate::knowledge_graph::kg_structs::KnowledgeFrontmatter {
            title: Some("B memory".into()),
            tags: vec!["lesson".into()],
            status: Some("pinned".into()),
            ..Default::default()
        },
        Some(B_MEMORY),
    );

    // There is one live Buddy service; publish B's persona, then switch the service to A.
    // Both projects intentionally share the mode, archetype and Buddy identity name.
    for (root, marker) in [(&b, "WIRE-B"), (&a, "WIRE-A")] {
        let mut state = refact_buddy_core::state::default_buddy_state();
        state.identity.name = "Scoped Wire Buddy".into();
        state.personality.archetype_id = "helper_sprite".into();
        state.personality.prompt = format!("{marker}-PERSONA");
        buddy.install(&app, root.clone(), Some(state)).await;
        let parent_id = format!("{marker}-parent");
        let session = chat(
            &app,
            &parent_id,
            MODE,
            &provider.model_id,
            false,
            Some(root),
        )
        .await;
        let mut turn = spawn_turn(&app, &session).await;
        let request = tokio::select! {
            biased;
            request = provider.next_request(&parent_id) => request,
            result = &mut turn => panic!("parent {parent_id} finished before a provider request: {result:?}"),
        };
        assert_runtime_instruction(&request, &format!("{marker}-SYSTEM"));
        assert_runtime_instruction(&request, &format!("{marker}-PERSONA"));
        finish(turn).await;
    }

    let parent = Some("WIRE-B-parent".to_owned());
    let id = "stateless-scope-wire-child";
    let config = crate::subchat::resolve_subchat_config_with_parent(
        app.gcx.clone(),
        SUBAGENT,
        false,
        Some(id.into()),
        None,
        parent.clone(),
        None,
        parent,
        Some(vec![SUBAGENT.into()]),
        1,
        true,
        None,
        MODE.into(),
        None,
        None,
        None,
        None,
        None,
        1,
    )
    .await
    .unwrap();
    let mut child = {
        let gcx = app.gcx.clone();
        AbortOnDropHandle::new(tokio::spawn(async move {
            crate::subchat::run_subchat(
                gcx,
                vec![ChatMessage::new("user".into(), "child question".into())],
                config,
            )
            .await
        }))
    };
    let request = tokio::select! {
        biased;
        request = provider.next_request("the bound stateless child") => request,
        result = &mut child => panic!("stateless child finished before a provider request: {:?}", result.map(|result| result.map(|_| ()))),
    };
    assert_base_system_prompt(&request);
    let context = wire_context(&request, "user");
    assert_eq!(context.matches("WIRE-B-SYSTEM").count(), 1, "{request}");
    assert_eq!(context.matches("WIRE-B-PERSONA").count(), 1, "{request}");
    assert_eq!(request["max_tokens"], 731, "{request}");
    assert_eq!(
        request["tools"],
        json!(crate::tools::tools_list::provider_tool_specs(true))
    );
    assert!(available_names(&request).contains(SUBAGENT), "{request}");
    let wire = request.to_string();
    assert!(wire.contains(B_MEMORY), "{request}");
    assert!(
        !wire.contains("WIRE-A-") && !wire.contains(PROJECT_MEMORY),
        "{request}"
    );
    assert!(child
        .await
        .unwrap()
        .unwrap()
        .messages
        .iter()
        .any(|message| message.role == "assistant"
            && message.content.content_text_only().contains("done")));
    assert!(app.chat.sessions.committed_session(id).is_none());
}

/// A warm scope serves its persona without waiting for the Buddy service (moved from
/// `preamble_governance_tests.rs`).
pub async fn a_warm_scope_serves_its_persona_without_waiting_for_the_buddy_service(
    buddy: &dyn PreambleBuddy,
) {
    let (_temp, app, workspace) = fixture().await;
    write_mode(
        &workspace,
        "persona_warm_fixture",
        "WARM %BUDDY_PERSONALITY%",
        &[],
    );
    write_mode(
        &workspace,
        "persona_other_fixture",
        "OTHER %BUDDY_PERSONALITY%",
        &[],
    );
    publish(&app).await;
    buddy.install(&app, workspace.clone(), None).await;
    crate::chat::prompts::clear_buddy_persona_cache_for_tests();
    let mut provider = provider(&app, "r5-persona").await;
    let warm = persona_prompt(
        buddy,
        &app,
        &mut provider,
        "r5-persona-warm",
        "persona_warm_fixture",
        &workspace,
        None,
    )
    .await;
    assert!(warm.starts_with("WARM "), "{warm}");
    assert!(warm.contains(PERSONA_TEXT), "{warm}");
    // Another mode in the same scope while the service is busy for the whole turn: a persona in
    // its prompt can only come from what the scope already knows.
    let busy = persona_prompt(
        buddy,
        &app,
        &mut provider,
        "r5-persona-other",
        "persona_other_fixture",
        &workspace,
        Some(std::time::Duration::ZERO),
    )
    .await;
    assert!(busy.starts_with("OTHER "), "{busy}");
    assert!(
        busy.contains(PERSONA_TEXT),
        "a warm scope lost its persona: {busy}"
    );
}
