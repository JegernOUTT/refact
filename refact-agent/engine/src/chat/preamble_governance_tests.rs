//! Round 4: a history keeps the governance it was sent under and a genuinely ungoverned one is
//! repaired like a context rebuild; a chat's policy scope, registry and catalog stay its own for
//! the whole turn and across restores.
use super::*;
use crate::chat::types::CompressionPhase;
use crate::yaml_configs::customization_registry::tests::hold_registry_loads;
use crate::yaml_configs::mode_scope::{chat_mode_scope, ModeScope};

// Loads held in these tests are released only after the step under test: a step that waits for
// one never completes within any bound.
const EMPTY_MODE: &str = "empty_fixture";
const LATE_PROMPT_R4: &str = "LATE-PROMPT-R4-3f9a";

/// The next provider request of `session`'s running turn. The turn must neither pause nor fail
/// on the way: a stop is reported at once instead of after the provider timeout.
async fn next_request_without_stopping(
    session: &Arc<AMutex<ChatSession>>,
    provider: &mut Provider,
    waiting_for: &str,
) -> Value {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if let Ok(request) = provider.requests.try_recv() {
                return request;
            }
            {
                let live = session.lock().await;
                assert!(
                    live.runtime.pause_reasons.is_empty(),
                    "the {waiting_for} stopped for a confirmation: {:?}",
                    live.runtime.pause_reasons
                );
                if live.runtime.state == SessionState::Error {
                    let reported = live
                        .messages
                        .iter()
                        .rev()
                        .find(|message| message.role == refact_chat_api::internal_roles::ERROR_ROLE)
                        .map(|message| message.content.content_text_only());
                    panic!(
                        "the {waiting_for} failed: {:?} {reported:?}",
                        live.runtime.error
                    );
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no provider request for the {waiting_for}"))
}

/// Appends `text` as the next prompt and runs its turn to the end; returns its request.
async fn send_text(
    app: &AppState,
    session: &Arc<AMutex<ChatSession>>,
    provider: &mut Provider,
    text: &str,
) -> Value {
    session
        .lock()
        .await
        .add_message(ChatMessage::new("user".into(), text.into()));
    let turn = spawn_turn(app, session).await;
    let request = next_request_without_stopping(session, provider, text).await;
    finish(turn).await;
    request
}

/// Marks a chat as a subagent's: its turns can never stop for a confirmation.
fn non_interactive(session: &mut ChatSession) {
    session.thread.parent_id = Some(format!("{}-parent", session.chat_id));
    session.thread.link_type = Some("subagent".into());
}

/// Commit a reconstructed conversation payload. The production reconstruction assembler
/// outputs conversation/context, not the old chat's system or mode preamble.
async fn rebuild(app: &AppState, session: &Arc<AMutex<ChatSession>>) {
    use crate::chat::context_rebuild::{commit_report_then_observe, status, RebuildSource};
    let (source, thread, payload) = {
        let mut live = session.lock().await;
        live.active_compression_attempt = Some(1);
        status(&mut live, CompressionPhase::Running, None);
        let payload = refact_core::active_context::active_context(&live.messages)
            .unwrap()
            .messages;
        (
            RebuildSource::capture(&live).unwrap(),
            live.thread.clone(),
            // Governance refusal emits a UI-only error, never a reconstruction message.
            refact_chat_api::diagnostics::filter_ui_only_messages(payload)
                .into_iter()
                .filter(|message| message.role != "system"
                    && !(message.role == "cd_instruction" && message.tool_call_id == "refact_runtime_context"))
                .collect::<Vec<_>>(),
        )
    };
    let count = payload.len();
    let report = refact_core::active_context::make_reconstruction_report(
        payload,
        refact_core::active_context::ReconstructionMetadata::default(),
    )
    .unwrap();
    commit_report_then_observe(
        app.gcx.clone(),
        session,
        report,
        &source,
        1,
        &thread,
        &std::sync::atomic::AtomicBool::new(false),
        "test",
        count,
    )
    .await
    .unwrap();
    assert!(session.lock().await.thread.sent_provider_history.is_none());
}

async fn publish_late_prompt(app: &AppState, workspace: &Path) {
    write_mode(workspace, EMPTY_MODE, LATE_PROMPT_R4, &[]);
    invalidate_all_registry_caches(app.gcx.clone()).await;
    publish(app).await;
}

// ---- Item 1: an ordinary publication never rewrites the head of an already-sent history ----

async fn empty_prompt_history_keeps_its_head(name: &str, interactive: bool) {
    let (_temp, app, workspace) = fixture().await;
    write_mode(&workspace, EMPTY_MODE, "", &[]);
    publish(&app).await;
    let mut provider = provider(&app, name).await;
    let mut session = new_session(
        name,
        EMPTY_MODE,
        &provider.model_id,
        false,
        Some(&workspace),
    );
    if !interactive {
        non_interactive(&mut session);
    }
    let session = register(&app, session).await;
    let first = send_text(&app, &session, &mut provider, "hello").await;
    assert!(
        session.lock().await.thread.sent_provider_history.is_some(),
        "the first request was not recorded as sent"
    );

    publish_late_prompt(&app, &workspace).await;
    let next = send_text(&app, &session, &mut provider, "after the publication").await;
    assert!(
        !next.to_string().contains(LATE_PROMPT_R4),
        "an ordinary publication rewrote the head of the sent history: {next}"
    );
    assert_eq!(
        next["messages"][0], first["messages"][0],
        "the head of the sent history changed"
    );

    // A context rebuild is an authorized boundary: the published prompt governs after it.
    rebuild(&app, &session).await;
    let rebuilt = send_text(&app, &session, &mut provider, "after the rebuild").await;
    assert_runtime_instruction(&rebuilt, LATE_PROMPT_R4);

    // And a new chat in that mode starts with it.
    let fresh = register(
        &app,
        new_session(
            &format!("{name}-new"),
            EMPTY_MODE,
            &provider.model_id,
            false,
            Some(&workspace),
        ),
    )
    .await;
    let request = send_text(&app, &fresh, &mut provider, "hello").await;
    assert_runtime_instruction(&request, LATE_PROMPT_R4);
}

#[tokio::test]
async fn an_empty_prompt_history_keeps_its_head_after_its_mode_gains_a_prompt() {
    empty_prompt_history_keeps_its_head("r4-empty-head", true).await;
}

#[tokio::test]
async fn a_subagents_empty_prompt_history_keeps_its_head_after_its_mode_gains_a_prompt() {
    empty_prompt_history_keeps_its_head("r4-empty-head-subagent", false).await;
}

async fn ungoverned_sent_history_is_repaired(name: &str, interactive: bool) {
    let (_temp, app, workspace) = fixture().await;
    write_mode(&workspace, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    publish(&app).await;
    let mut provider = provider(&app, name).await;
    // A real checkpoint of this provider route, taken from another chat's answered request.
    let donor = register(
        &app,
        new_session(
            &format!("{name}-donor"),
            GOVERNED_MODE,
            &provider.model_id,
            false,
            Some(&workspace),
        ),
    )
    .await;
    send_text(&app, &donor, &mut provider, "hello").await;
    let checkpoint = donor
        .lock()
        .await
        .thread
        .sent_provider_history
        .clone()
        .expect("the donor's request was not recorded as sent");

    // A restored history that lost its governing prompt after its provider history was sent.
    let mut restored = new_session(
        name,
        GOVERNED_MODE,
        &provider.model_id,
        false,
        Some(&workspace),
    );
    if !interactive {
        non_interactive(&mut restored);
    }
    answered_history(&mut restored, None);
    restored.thread.sent_provider_history = Some(checkpoint.clone());
    let restored = register(&app, restored).await;
    let request = send_text(&app, &restored, &mut provider, "hello").await;
    assert_governed_history(&request, GOVERNING_PROMPT);
    assert_ne!(
        restored.lock().await.thread.sent_provider_history.as_ref(),
        Some(&checkpoint),
        "the repaired history kept the checkpoint of the history it replaced"
    );
}

#[tokio::test]
async fn an_ungoverned_sent_history_is_repaired_without_a_pause() {
    ungoverned_sent_history_is_repaired("r4-ungoverned", true).await;
}

#[tokio::test]
async fn a_subagents_ungoverned_sent_history_is_repaired_without_failing() {
    ungoverned_sent_history_is_repaired("r4-ungoverned-subagent", false).await;
}

// ---- Item 2: optional mode context can render empty without erasing the shipped head ----

#[tokio::test]
async fn an_empty_optional_mode_render_keeps_the_base_and_user_message() {
    let (_temp, app, workspace) = fixture().await;
    write_mode(&workspace, "rendered_empty_fixture", "%SYSTEM_INFO%", &[]);
    publish(&app).await;
    let mut provider = provider(&app, "r4-rendered-empty").await;
    let session = chat(
        &app,
        "r4-rendered-empty",
        "rendered_empty_fixture",
        &provider.model_id,
        false,
        Some(&workspace),
    )
    .await;
    let turn = spawn_turn(&app, &session).await;
    let request = next_request_without_stopping(&session, &mut provider, "empty mode render").await;
    finish(turn).await;
    assert_base_system_prompt(&request);
    assert_eq!(without_availability(&request)[1..], [("user".to_owned(), "hello".to_owned())]);
    assert!(!request.to_string().contains("%SYSTEM_INFO%"), "{request}");
}

// ---- Item 3: the policy scope is pinned for the turn and survives a restore ----

/// Makes `folders` the open workspace; its first folder becomes the new-chat scope.
async fn open_workspace(app: &AppState, folders: Vec<PathBuf>) {
    *app.gcx.documents_state.workspace_folders.lock().unwrap() = folders;
    app.gcx.client_state_refresh.workspace_changed(&app.gcx);
    publish(app).await;
}

async fn scoped_restore_analyzer(app: &AppState, a: &Path, b: &Path) {
    // The shipped analyzer reserves 32k output tokens; the loopback model has a 32k
    // total window. Give this fixture's analyzer room to receive the actual transcript.
    for (root, marker) in [(a, "RESTORE-ANALYZER-A"), (b, "RESTORE-ANALYZER-B")] {
        let dir = root.join(".refact/subagents");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("mode_transition.yaml"),
            format!(
                "schema_version: 1\nid: mode_transition\nsubchat:\n  n_ctx: 32768\n  max_new_tokens: 512\nmessages:\n  user_template: |-\n    {marker} {{target_mode}}\n    {{annotated_message_list}}\n"
            ),
        )
        .unwrap();
    }
    invalidate_all_registry_caches(app.gcx.clone()).await;
    publish(app).await;
}

async fn migrate_restored_scope(
    app: &AppState,
    session: &Arc<AMutex<ChatSession>>,
    provider: &mut Provider,
    respond: &tokio::sync::mpsc::UnboundedSender<String>,
    expected_root: &Path,
) {
    const TRIGGER: &str = "hello from the restored conversation";
    const SUMMARY: &str = "The earlier question was answered.";
    let trigger_id = {
        let mut live = session.lock().await;
        assert_eq!(live.thread.model_contract_version, 0, "opening migrated the chat");
        assert_eq!(
            live.messages.iter().map(|m| (m.role.as_str(), m.content.content_text_only())).collect::<Vec<_>>(),
            [("user", "earlier question".to_owned()), ("assistant", "earlier answer".to_owned())],
            "opening rewrote the transcript",
        );
        assert_eq!(chat_mode_scope(&app.gcx, &live.thread), Some(ModeScope::Project(expected_root.into())));
        assert_eq!(provider.connections.load(Ordering::SeqCst), 0);
        live.add_message(ChatMessage::new("user".into(), TRIGGER.into()));
        live.messages.last().unwrap().message_id.clone()
    };
    let reply = |content: &str| {
        let delta = json!({"choices":[{"index":0,"delta":{"content":content},"finish_reason":"stop"}]});
        let body = format!("data: {delta}\n\ndata: [DONE]\n\n");
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    };
    let turn = spawn_turn(app, session).await;
    let analysis = next_request_without_stopping(session, provider, "restore reconstruction").await;
    assert_base_system_prompt(&analysis);
    let analyzer_prompt = wire_context(&analysis, "user");
    assert!(analyzer_prompt.contains(&format!("RESTORE-ANALYZER-A {GOVERNED_MODE}")), "{analysis}");
    for text in ["earlier question", "earlier answer", TRIGGER] {
        assert!(analyzer_prompt.contains(text), "analysis omitted {text:?}: {analysis}");
    }
    assert!(!analyzer_prompt.contains("RESTORE-ANALYZER-B"), "{analysis}");
    respond.send(reply(&format!("<summary>{SUMMARY}</summary><handoff_message>Continue after the earlier exchange.</handoff_message>"))).unwrap();

    let request = next_request_without_stopping(session, provider, "migrated continuation").await;
    assert_runtime_instruction(&request, FOREIGN_PROMPT);
    let prompt = wire_context(&request, "user");
    assert!(!prompt.contains(GOVERNING_PROMPT), "{request}");
    assert!(prompt.contains(SUMMARY), "{request}");
    // This text-only request can append its own no-tools notice after the input.
    let messages = without_availability(&request);
    assert_eq!(messages.last(), Some(&("user".into(), TRIGGER.into())), "{request}");
    assert_eq!(prompt.matches(TRIGGER).count(), 1, "{request}");
    respond.send(reply("done")).unwrap();
    finish(turn).await;
    assert_eq!(provider.connections.load(Ordering::SeqCst), 2);
    let live = session.lock().await;
    assert_eq!(live.thread.model_contract_version, refact_chat_api::CURRENT_MODEL_CONTRACT_VERSION);
    assert_eq!(live.thread.mode, GOVERNED_MODE);
    assert_eq!(chat_mode_scope(&app.gcx, &live.thread), Some(ModeScope::Project(expected_root.into())));
    let active = refact_core::active_context::active_context(&live.messages).unwrap();
    let trigger = active.messages.iter().find(|message| message.message_id == trigger_id).unwrap();
    assert_eq!(trigger.content.content_text_only(), TRIGGER);
}

#[tokio::test]
async fn a_workspace_switch_between_prompt_assembly_and_a_tool_step_keeps_the_chats_rules() {
    let (_temp, app, a, b) = two_projects().await;
    let mut provider = provider(&app, "r4-switch").await;
    // A chat bound to no project, admitted while project A is the new-chat scope.
    let session = chat(
        &app,
        "r4-switch",
        GOVERNED_MODE,
        &provider.model_id,
        false,
        None,
    )
    .await;
    let switched = Arc::new(AtomicUsize::new(0));
    let hook: Hook = {
        let (app, a, b, switched) = (app.clone(), a.clone(), b.clone(), switched.clone());
        Arc::new(move || {
            let (app, a, b, switched) = (app.clone(), a.clone(), b.clone(), switched.clone());
            async move {
                if switched.fetch_add(1, Ordering::SeqCst) == 0 {
                    open_workspace(&app, vec![b, a]).await;
                }
            }
            .boxed()
        })
    };
    let _hook = hook_installation(&session, Point::BeforeDispatch, hook).await;
    let turn = spawn_turn(&app, &session).await;
    let request = next_request_without_stopping(&session, &mut provider, "Send").await;
    finish(turn).await;
    assert!(switched.load(Ordering::SeqCst) >= 1, "the switch never ran");
    assert_governed_prompt_only(&request, FOREIGN_PROMPT);
    let (asks, denials) = confirm(&app, &session, &provider.model_id).await;
    assert!(
        asks.is_empty(),
        "project B's rules governed an A chat's tool step: {asks:?}"
    );
    assert_eq!(tool_names(&denials), ["cat"], "{denials:?}");
}

#[tokio::test]
async fn a_rootless_chat_admitted_in_a_and_restored_under_b_keeps_a() {
    let (_temp, app, a, b) = two_projects().await;
    scoped_restore_analyzer(&app, &a, &b).await;
    let (respond, responses) = tokio::sync::mpsc::unbounded_channel();
    let mut provider = provider_with_responses(&app, "r4-restored", false, Some(responses)).await;
    open_workspace(&app, vec![b.clone()]).await;
    // Saved in global storage, bound to no project, admitted while A was the new-chat scope.
    let id = "r4-restored-rootless";
    let path = app
        .gcx
        .config_dir
        .join("trajectories")
        .join(format!("{id}.json"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let trajectory = json!({
        "id": id, "title": "rootless", "model": provider.model_id, "mode": GOVERNED_MODE,
        "tool_use": "agent", "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:01Z", "include_project_info": false,
        "admission_scope": {"kind": "project", "root": a},
        "messages": [
            {"role": "user", "content": "earlier question"},
            {"role": "assistant", "content": "earlier answer"},
        ],
    });
    std::fs::write(&path, trajectory.to_string()).unwrap();
    let session =
        crate::chat::get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, id)
            .await
            .unwrap();
    migrate_restored_scope(&app, &session, &mut provider, &respond, &a).await;
    let (asks, denials) = confirm(&app, &session, &provider.model_id).await;
    assert!(
        asks.is_empty(),
        "the restore moved an A chat to B's rules: {asks:?}"
    );
    assert_eq!(tool_names(&denials), ["cat"], "{denials:?}");
}

// ---- Item 4: a bound chat resolves from its own committed registry ----

#[tokio::test]
async fn a_cold_b_bound_first_send_refuses_without_waiting_or_foreign_policy() {
    let (_temp, app, _a, b) = two_projects_cold_b().await;
    let mut provider = provider(&app, "cold-b-first-send").await;
    let held = hold_registry_loads(&app.gcx, &b);
    let session = chat(
        &app,
        "cold-b-first-send",
        GOVERNED_MODE,
        &provider.model_id,
        false,
        Some(&b),
    )
    .await;
    let turn = spawn_turn(&app, &session).await;
    tokio::time::timeout(std::time::Duration::from_secs(3), turn)
        .await
        .expect("cold B first send waited for its held registry loader")
        .unwrap();
    assert_refused_without_request(&provider, &session, GOVERNED_MODE).await;

    held.close();
    app.gcx.committed_registries.settle().await;
    let retry = chat(
        &app,
        "cold-b-retry",
        GOVERNED_MODE,
        &provider.model_id,
        false,
        Some(&b),
    )
    .await;
    let turn = spawn_turn(&app, &retry).await;
    let request = next_request_without_stopping(&retry, &mut provider, "B retry").await;
    finish(turn).await;
    assert_governed_prompt_only(&request, GOVERNING_PROMPT);
    assert!(!request.to_string().contains(FOREIGN_PROMPT));
}

#[tokio::test]
async fn a_chat_admitted_under_a_uses_its_committed_modes_after_b_becomes_effective() {
    let (_temp, app, a, b) = two_projects().await;
    let mut provider = provider(&app, "r4-admitted").await;
    let session = chat(
        &app,
        "r4-admitted",
        GOVERNED_MODE,
        &provider.model_id,
        false,
        Some(&a),
    )
    .await;
    app.gcx.committed_registries.settle().await;
    open_workspace(&app, vec![b.clone(), a.clone()]).await;
    invalidate_customization_caches(&app.gcx, false);
    let held = hold_registry_loads(&app.gcx, &a);
    let turn = spawn_turn(&app, &session).await;
    let request = tokio::time::timeout(TIMEOUT, provider.requests.recv())
        .await
        .expect("an A chat waited for A's held registry load after B became effective")
        .unwrap();
    assert_governed_prompt_only(&request, FOREIGN_PROMPT);
    finish(turn).await;
    let (asks, denials) =
        tokio::time::timeout(TIMEOUT, confirm(&app, &session, &provider.model_id))
            .await
            .expect("an A chat's tool step waited for A's held registry load");
    assert!(asks.is_empty(), "{asks:?}");
    assert_eq!(tool_names(&denials), ["cat"], "{denials:?}");
    held.close();
}

// ---- Item 5: the catalog follows the chat's scope and the registry publication ----

/// A project mode offering exactly `tools`.
fn write_mode_with_tools(root: &Path, id: &str, prompt: &str, tools: &[&str]) {
    let dir = root.join(".refact/modes");
    std::fs::create_dir_all(&dir).unwrap();
    let tools = tools.join(", ");
    std::fs::write(
        dir.join(format!("{id}.yaml")),
        format!("schema_version: 1\nid: {id}\ntitle: {id}\nprompt: {prompt:?}\ntools: [{tools}]\n"),
    )
    .unwrap();
}

#[tokio::test]
async fn a_non_worktree_chat_in_another_project_is_offered_its_own_projects_tools() {
    let (_temp, app, _a, b) = two_projects().await;
    write_mode_with_tools(&b, GOVERNED_MODE, GOVERNING_PROMPT, &["cat"]);
    invalidate_all_registry_caches(app.gcx.clone()).await;
    commit_registry(&app, &b).await;
    publish(&app).await;
    let mut provider = provider_with(&app, "r4-catalog-b", true).await;
    let session = chat(
        &app,
        "r4-catalog-b",
        GOVERNED_MODE,
        &provider.model_id,
        false,
        Some(&b),
    )
    .await;
    session.lock().await.active_command.allowed_tools = vec!["cat".into(), "tree".into()];
    let turn = spawn_turn(&app, &session).await;
    let request = next_request_without_stopping(&session, &mut provider, "Send in project B").await;
    finish(turn).await;
    let names = available_names(&request);
    assert!(names.contains("cat"), "{names:?}");
    assert!(
        !names.contains("tree"),
        "a B chat was offered project A's tools: {names:?}"
    );
}

fn catalog_names(catalog: &refact_runtime_api::ToolCatalogSnapshot) -> HashSet<String> {
    catalog
        .index
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect()
}

#[tokio::test]
async fn a_catalog_built_before_a_registry_publication_is_replaced_by_it() {
    let (_temp, app, workspace) = fixture().await;
    write_mode_with_tools(
        &workspace,
        GOVERNED_MODE,
        GOVERNING_PROMPT,
        &["cat", "tree"],
    );
    publish(&app).await;
    let acquire = || {
        app.tool_registry.acquire_tool_catalog_with_intent(
            GOVERNED_MODE,
            None,
            None,
            refact_runtime_api::ToolCatalogIntent::Policy,
        )
    };
    let warm = acquire().await;
    assert!(catalog_names(&warm).contains("tree"));
    // The mode drops `tree`; its registry and fresh-chat publication are still pending.
    write_mode_with_tools(&workspace, GOVERNED_MODE, GOVERNING_PROMPT, &["cat"]);
    let held = hold_registry_loads(&app.gcx, &workspace);
    invalidate_customization_caches(&app.gcx, true);
    let pending = tokio::time::timeout(TIMEOUT, acquire())
        .await
        .expect("a catalog build waited for the pending publication");
    assert!(catalog_names(&pending).contains("cat"));
    held.close();
    app.gcx.committed_registries.settle().await;
    publish(&app).await;
    // The previous publication's catalog may serve while one built after it replaces it.
    let published = tokio::time::timeout(TIMEOUT, async {
        loop {
            let catalog = acquire().await;
            if !catalog_names(&catalog).contains("tree") {
                return catalog;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a catalog built before the publication stayed cached after it");
    assert!(catalog_names(&published).contains("cat"));
}

// ---- Item 7: a chat's scope hint belongs to the owner it was recorded for ----

#[tokio::test]
async fn a_replacing_owner_published_while_locked_never_inherits_the_previous_scope() {
    let (_temp, app, a, b) = two_projects().await;
    let first = register(
        &app,
        new_session("r4-replaced", GOVERNED_MODE, "", false, Some(&a)),
    )
    .await;
    let thread = first.lock().await.thread.clone();
    assert_eq!(
        chat_mode_scope(&app.gcx, &thread),
        Some(ModeScope::Project(a.clone()))
    );
    let (_second, _held) = register_locked(
        &app,
        new_session("r4-replaced", GOVERNED_MODE, "", false, Some(&b)),
    )
    .await;
    assert_ne!(
        chat_mode_scope(&app.gcx, &thread),
        Some(ModeScope::Project(a.clone())),
        "the replacing owner resolved in the replaced owner's scope"
    );
}

#[tokio::test]
async fn a_replaced_owner_never_overwrites_its_replacements_scope() {
    let (_temp, app, a, b) = two_projects().await;
    let first = register(
        &app,
        new_session("r4-stale", GOVERNED_MODE, "", false, Some(&a)),
    )
    .await;
    let thread = first.lock().await.thread.clone();
    let second = register(
        &app,
        new_session("r4-stale", GOVERNED_MODE, "", false, Some(&b)),
    )
    .await;
    assert!(app.chat.sessions.is_committed_owner("r4-stale", &second));
    assert_eq!(
        chat_mode_scope(&app.gcx, &thread),
        Some(ModeScope::Project(b.clone()))
    );
    {
        let mut stale = first.lock().await;
        stale.thread.title = "changed after its replacement".into();
        stale.increment_version();
    }
    assert_eq!(
        chat_mode_scope(&app.gcx, &thread),
        Some(ModeScope::Project(b.clone())),
        "a replaced owner overwrote its replacement's scope"
    );
}

// ---- Item 3: a rootless chat's admission scope is pinned and saved with it ----

#[tokio::test]
async fn a_rootless_chat_pins_its_admission_scope_and_saves_it() {
    let (_temp, app, a, _b) = two_projects().await;
    let mut provider = provider(&app, "r4-admission").await;
    let session = register(
        &app,
        new_session(
            "r4-admission",
            GOVERNED_MODE,
            &provider.model_id,
            false,
            None,
        ),
    )
    .await;
    send_text(&app, &session, &mut provider, "hello").await;
    let live = session.lock().await;
    assert_eq!(live.admission_scope, Some(ModeScope::Project(a.clone())));
    let saved = serde_json::to_value(crate::chat::trajectories::trajectory_snapshot_from_session(
        &live,
    ))
    .unwrap();
    assert_eq!(
        saved["admission_scope"],
        json!({"kind": "project", "root": a}),
        "{saved}"
    );
}

// ---- Item 9: the whole prompt chain never waits for the chat's lock ----

#[tokio::test]
async fn the_prompt_chain_never_waits_for_the_chats_lock() {
    let (_temp, app, workspace) = fixture().await;
    let session = register(
        &app,
        new_session("r4-chain", "agent", "", true, Some(&workspace)),
    )
    .await;
    let thread = session.lock().await.thread.clone();
    let catalog = app
        .tool_registry
        .acquire_tool_catalog("agent", None, None)
        .await;
    let scope = ModeScope::Project(workspace.clone());
    let meta = crate::call_validation::ChatMeta {
        chat_id: "r4-chain".into(),
        chat_mode: "agent".into(),
        include_project_info: true,
        ..Default::default()
    };
    let pinned = crate::chat::prompts::PinnedPrompt {
        thread: &thread,
        scope: &scope,
        allowed_tools: &[],
        template: None,
    };
    let tools = HashSet::from(["python".to_owned(), "cat".to_owned()]);
    let _held = session.lock().await;
    tokio::time::timeout(
        TIMEOUT,
        crate::chat::prompts::system_prompt_add_extra_instructions_for(
            app.clone(),
            "%CODE_MODE% %BUDDY_PERSONALITY% %ENVIRONMENT_INFO% %PROJECT_CONFIGS%".into(),
            tools,
            &meta,
            &None,
            "agent",
            Some(&pinned),
        ),
    )
    .await
    .expect("prompt preparation waited for the chat's lock");
    tokio::time::timeout(
        TIMEOUT,
        crate::tools::tools_list::filter_tool_catalog_for_chat_with(&app, "r4-chain", &[], catalog),
    )
    .await
    .expect("the preamble's catalog filter waited for the chat's lock");
}

// ---- Item 10: a subagent tool step uses the committed registry ----

#[tokio::test]
async fn a_subagent_tool_step_never_waits_for_a_registry_reload() {
    let (_temp, app, workspace) = fixture().await;
    publish(&app).await;
    commit_registry(&app, &workspace).await;
    crate::subchat::load_subchat_params(app.gcx.clone(), "code_edit")
        .await
        .unwrap();
    let held = hold_registry_loads(&app.gcx, &workspace);
    invalidate_customization_caches(&app.gcx, false);
    tokio::time::timeout(
        TIMEOUT,
        crate::subchat::load_subchat_params(app.gcx.clone(), "code_edit"),
    )
    .await
    .expect("a subagent's parameters waited for a held registry reload")
    .unwrap();
    held.close();
}

// ---- Item 2: dispatch verifies the request carries exactly the decided governance ----

#[tokio::test]
async fn a_governing_message_changed_after_the_decision_is_never_sent() {
    let (_temp, app, workspace) = fixture().await;
    write_mode(&workspace, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    publish(&app).await;
    let provider = provider(&app, "r4-tampered").await;
    let session = chat(
        &app,
        "r4-tampered",
        GOVERNED_MODE,
        &provider.model_id,
        false,
        Some(&workspace),
    )
    .await;
    let hook: Hook = {
        let session = session.clone();
        Arc::new(move || {
            let session = session.clone();
            async move {
                let mut live = session.lock().await;
                if let Some(head) = live.messages.first_mut().filter(|m| m.role == "system") {
                    head.content = ChatContent::SimpleText("TAMPERED-HEAD-71c0".into());
                }
            }
            .boxed()
        })
    };
    let _hook = hook_installation(&session, Point::BeforeDispatch, hook).await;
    let turn = spawn_turn(&app, &session).await;
    finish(turn).await;
    assert_eq!(
        provider.connections.load(Ordering::SeqCst),
        0,
        "a request left with a governing message other than the one decided"
    );
}

// ==== Round 5 ====

// ---- Item 1: one policy resolution per turn ----

#[tokio::test]
async fn a_policy_edit_after_the_turns_policy_read_never_fails_its_first_send() {
    let (_temp, app, workspace) = fixture().await;
    write_mode(&workspace, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    publish(&app).await;
    let mut provider = provider(&app, "r5-policy-once").await;
    let session = chat(
        &app,
        "r5-policy-once",
        GOVERNED_MODE,
        &provider.model_id,
        false,
        Some(&workspace),
    )
    .await;
    let edited = Arc::new(AtomicUsize::new(0));
    let hook: Hook = {
        let (app, workspace, edited) = (app.clone(), workspace.clone(), edited.clone());
        Arc::new(move || {
            let (app, workspace, edited) = (app.clone(), workspace.clone(), edited.clone());
            async move {
                if edited.fetch_add(1, Ordering::SeqCst) == 0 {
                    // The same mode in the same scope becomes explicitly empty.
                    write_mode(&workspace, GOVERNED_MODE, "", &[]);
                    invalidate_all_registry_caches(app.gcx.clone()).await;
                    publish(&app).await;
                }
            }
            .boxed()
        })
    };
    let _hook = hook_installation(&session, Point::AfterPolicy, hook).await;
    let turn = spawn_turn(&app, &session).await;
    let request = next_request_without_stopping(&session, &mut provider, "admitted Send").await;
    finish(turn).await;
    assert!(edited.load(Ordering::SeqCst) >= 1, "the edit never ran");
    assert_governed_prompt_only(&request, GOVERNING_PROMPT);
}

// ---- Item 2: what is sent is what was decided ----

#[tokio::test]
async fn python_removed_between_decision_and_dispatch_does_not_change_the_abi() {
    let (_temp, app, workspace) = fixture().await;
    write_mode_with_tools(
        &workspace,
        "r5_code_fixture",
        "%CODE_MODE%",
        &["python", "cat"],
    );
    publish(&app).await;
    let mut provider = provider_with(&app, "r5-code-head", true).await;
    let session = chat(
        &app,
        "r5-code-head",
        "r5_code_fixture",
        &provider.model_id,
        false,
        Some(&workspace),
    )
    .await;
    let removed = Arc::new(AtomicUsize::new(0));
    let hook: Hook = {
        let (app, workspace, removed) = (app.clone(), workspace.clone(), removed.clone());
        Arc::new(move || {
            let (app, workspace, removed) = (app.clone(), workspace.clone(), removed.clone());
            async move {
                if removed.fetch_add(1, Ordering::SeqCst) == 0 {
                    write_mode_with_tools(&workspace, "r5_code_fixture", "%CODE_MODE%", &["cat"]);
                    invalidate_all_registry_caches(app.gcx.clone()).await;
                    publish(&app).await;
                }
            }
            .boxed()
        })
    };
    let _hook = hook_installation(&session, Point::BeforeInstall, hook).await;
    let turn = spawn_turn(&app, &session).await;
    let request = next_request_without_stopping(&session, &mut provider, "Send").await;
    finish(turn).await;
    assert!(removed.load(Ordering::SeqCst) >= 1, "the removal never ran");
    let installed = session.lock().await.messages[0].content.content_text_only();
    assert_base_system_prompt(&request);
    assert!(request["tools"].as_array().unwrap().iter().any(|tool| tool["function"]["name"] == "python"));
    assert!(!request.to_string().contains("%CODE_MODE%"));
    assert_eq!(
        governing_system_prompt(&request),
        installed,
        "a newer catalog changed the decided head after the decision"
    );
}

#[tokio::test]
async fn a_restored_setup_transcript_without_its_head_is_repaired() {
    let (_temp, app, workspace) = fixture().await;
    write_mode(&workspace, "setup", GOVERNING_PROMPT, &[]);
    publish(&app).await;
    let mut provider = provider(&app, "r5-setup").await;
    let mut session = new_session(
        "r5-setup",
        "setup",
        &provider.model_id,
        false,
        Some(&workspace),
    );
    answered_history(&mut session, None);
    let session = register(&app, session).await;
    let request = send_text(&app, &session, &mut provider, "hello").await;
    assert_governed_history(&request, GOVERNING_PROMPT);
}

// ---- Item 3: an unrecorded global trajectory has no provenance ----

#[tokio::test]
async fn an_unrecorded_global_trajectory_restores_in_the_active_project_and_stays_pinned() {
    let (_temp, app, a, b) = two_projects().await;
    scoped_restore_analyzer(&app, &a, &b).await;
    let (respond, responses) = tokio::sync::mpsc::unbounded_channel();
    let mut provider = provider_with_responses(&app, "r5-legacy", false, Some(responses)).await;
    let id = "r5-legacy-global";
    let path = app
        .gcx
        .config_dir
        .join("trajectories")
        .join(format!("{id}.json"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let trajectory = json!({
        "id": id, "title": "legacy", "model": provider.model_id, "mode": GOVERNED_MODE,
        "tool_use": "agent", "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:01Z", "include_project_info": false,
        "messages": [
            {"role": "user", "content": "earlier question"},
            {"role": "assistant", "content": "earlier answer"},
        ],
    });
    std::fs::write(&path, trajectory.to_string()).unwrap();
    let session =
        crate::chat::get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, id)
            .await
            .unwrap();
    // A was active when the chat restored. Both reconstruction and Send must still
    // use it when B becomes active before the first model-triggering message.
    open_workspace(&app, vec![b.clone(), a.clone()]).await;
    migrate_restored_scope(&app, &session, &mut provider, &respond, &a).await;
    let (asks, denials) = confirm(&app, &session, &provider.model_id).await;
    assert!(
        asks.is_empty(),
        "the restored chat moved to B's rules: {asks:?}"
    );
    assert_eq!(tool_names(&denials), ["cat"], "{denials:?}");
}

// ---- Item 4: no refresh waits on a previously activated scope ----

#[tokio::test]
async fn a_send_in_a_warm_scope_never_waits_for_a_catalog_rebuild_after_a_publication() {
    let (_temp, app, workspace) = fixture().await;
    write_mode(&workspace, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    publish(&app).await;
    let mut provider = provider(&app, "r5-warm-catalog").await;
    let warm = chat(
        &app,
        "r5-warm-catalog",
        GOVERNED_MODE,
        &provider.model_id,
        false,
        Some(&workspace),
    )
    .await;
    send_text_after_prompt(&app, &warm, &mut provider).await;
    // The scope's catalog as of now: the next Send's differs from it only by the registry
    // publication advanced below, not by what the first Send's tools loaded on the way.
    let scope = ModeScope::Project(workspace.clone());
    app.tool_registry
        .acquire_tool_catalog_in_scope(
            GOVERNED_MODE,
            Some(&provider.model_id),
            None,
            refact_runtime_api::ToolCatalogIntent::UserFacing,
            Some(&scope.to_catalog()),
        )
        .await;
    let held = crate::app_state::catalog_build_gate::hold(&app.gcx);
    app.gcx
        .tool_catalog_generations
        .advance_registry_publication();
    let next = chat(
        &app,
        "r5-warm-catalog-next",
        GOVERNED_MODE,
        &provider.model_id,
        false,
        Some(&workspace),
    )
    .await;
    let turn = spawn_turn(&app, &next).await;
    let request = tokio::time::timeout(TIMEOUT, provider.requests.recv())
        .await
        .expect("a Send in a warm scope waited for a catalog rebuild")
        .unwrap();
    assert_governed_prompt_only(&request, GOVERNING_PROMPT);
    held.close();
    finish(turn).await;
}

/// Runs the turn for the prompt `chat` already appended.
async fn send_text_after_prompt(
    app: &AppState,
    session: &Arc<AMutex<ChatSession>>,
    provider: &mut Provider,
) -> Value {
    let turn = spawn_turn(app, session).await;
    let request = next_request_without_stopping(session, provider, "warm Send").await;
    finish(turn).await;
    request
}

#[tokio::test]
async fn a_just_published_root_never_waits_for_its_own_registry_load() {
    let (_temp, app, workspace) = fixture().await;
    write_mode(&workspace, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    // Commit the policy before blocking later disk reads, then publish that policy for fresh chats.
    commit_registry(&app, &workspace).await;
    let held = hold_registry_loads(&app.gcx, &workspace);
    tokio::time::timeout(TIMEOUT, publish(&app))
        .await
        .expect("fresh-chat publication waited for a second registry load");
    let catalog = tokio::time::timeout(
        TIMEOUT,
        app.tool_registry.acquire_tool_catalog_with_intent(
            GOVERNED_MODE,
            None,
            None,
            refact_runtime_api::ToolCatalogIntent::Policy,
        ),
    )
    .await
    .expect("a just-published root waited for a second load of its registry");
    assert!(catalog_names(&catalog).contains("cat"));
    held.close();
}

#[tokio::test]
async fn a_warm_scope_serves_its_persona_without_waiting_for_the_buddy_service() {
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
    install_buddy(&app, workspace.clone()).await;
    crate::chat::prompts::clear_buddy_persona_cache_for_tests();
    let mut provider = provider(&app, "r5-persona").await;
    let warm = persona_prompt(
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

// ---- Item 5: a subagent resolves in its caller's scope ----

fn write_subagent(root: &Path, id: &str, autonomous: bool) {
    let dir = root.join(".refact/subagents");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{id}.yaml")),
        format!(
            "schema_version: 2\nid: {id}\ntitle: {id}\ndescription: fixture\nsubchat:\n  stateful: false\n  n_ctx: 8000\n  max_new_tokens: 1000\n  autonomous_no_confirm: {autonomous}\ntools: []\n"
        ),
    )
    .unwrap();
}

#[tokio::test]
async fn a_subagent_invoked_from_a_b_chat_resolves_in_b() {
    let (_temp, app, a, b) = two_projects().await;
    write_subagent(&a, "r5_agent", false);
    write_subagent(&b, "r5_agent", true);
    write_subagent(&b, "r5_b_only", true);
    invalidate_all_registry_caches(app.gcx.clone()).await;
    commit_registry(&app, &b).await;
    publish(&app).await;
    let provider = provider(&app, "r5-subagent").await;
    register(
        &app,
        new_session(
            "r5-subagent-parent",
            GOVERNED_MODE,
            &provider.model_id,
            false,
            Some(&b),
        ),
    )
    .await;
    let resolve = |tool: &'static str| {
        crate::subchat::resolve_subchat_config(
            app.gcx.clone(),
            tool,
            false,
            None,
            None,
            Some("r5-subagent-parent".into()),
            None,
            Some("r5-subagent-parent".into()),
            None,
            5,
            true,
            None,
            "agent".into(),
        )
    };
    let config = resolve("r5_agent")
        .await
        .expect("the caller's subagent is unavailable");
    assert!(
        config.autonomous_no_confirm,
        "project A's definition governed a B chat's subagent"
    );
    resolve("r5_b_only")
        .await
        .expect("a subagent of the caller's project is not invocable");
}

// ---- Item 8: dispatch ignores what never selects the governing policy ----

#[tokio::test]
async fn a_live_task_custody_rebind_after_the_decision_keeps_the_governed_send() {
    assert_live_task_custody_rebind_at(Point::BeforeDispatch, "p5-custody").await;
}

#[tokio::test]
async fn provider_admission_allows_a_live_task_custody_rebind() {
    assert_live_task_custody_rebind_at(Point::BeforeProviderAdmission, "p5-provider-custody").await;
}

async fn assert_live_task_custody_rebind_at(point: Point, provider_name: &str) {
    use crate::tasks::{admission, custody, storage};
    use crate::worktrees::{service::WorktreeService, types::CreateWorktreeRequest};

    let (_temp, app, workspace) = fixture().await;
    crate::chat::verifier::tests::init_repo(&workspace);
    write_mode(&workspace, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    publish(&app).await;
    let mut provider = provider(&app, provider_name).await;
    let task = storage::create_task(app.gcx.clone(), "Custody transfer")
        .await
        .unwrap()
        .id;
    let (chat, agent, planner) = (
        format!("chat-{task}"),
        format!("agent-{task}"),
        format!("planner-{task}"),
    );
    let successor = format!("successor-{task}");
    admission::reserve(
        &app,
        &chat,
        &crate::coordination::roots::project_identity(&workspace),
        &planner,
        0,
    )
    .await
    .unwrap();
    struct EndAttempt(admission::Attempt);
    impl Drop for EndAttempt {
        fn drop(&mut self) {
            self.0.end();
        }
    }
    let _admission = EndAttempt(admission::current_attempt(&chat).unwrap());
    admission::wait_for_permit(&chat).await.unwrap();

    let mut card = crate::tools::tool_spawn_ab::tests::test_card();
    let card_id = card.id.clone();
    let checkout = WorktreeService::new(app.paths.cache_dir.clone(), workspace.clone())
        .unwrap()
        .create_worktree(CreateWorktreeRequest {
            kind: Some("task_agent".into()),
            task_id: Some(task.clone()),
            card_id: Some(card_id.clone()),
            agent_id: Some(agent.clone()),
            chat_id: Some(chat.clone()),
            ..Default::default()
        })
        .await
        .unwrap()
        .worktree
        .meta;
    card.column = "doing".into();
    card.assignee = Some(agent.clone());
    card.agent_chat_id = Some(chat.clone());
    card.agent_worktree = Some(checkout.root.to_string_lossy().into_owned());
    card.agent_worktree_name = Some(checkout.id.clone());
    card.agent_branch = checkout.branch.clone();
    storage::update_board_atomic(app.gcx.clone(), &task, |board| {
        board.transfer_owner(&planner, 1);
        board.cards.push(card);
        Ok(())
    })
    .await
    .unwrap();
    storage::claim_card(app.gcx.clone(), &task, &card_id, &chat, "custody-claim")
        .await
        .unwrap();

    let mut live = ChatSession::new(chat.clone());
    live.work_project_root = Some(workspace);
    live.thread = crate::tools::tool_task_spawn_agent::build_agent_thread_params(
        &chat,
        "Custody transfer",
        &provider.model_id,
        &task,
        &agent,
        &card_id,
        &planner,
        checkout,
    );
    live.thread.mode = GOVERNED_MODE.into();
    live.thread.include_project_info = false;
    live.thread.auto_enrichment_enabled = Some(false);
    let mut config = crate::subchat::test_support::minimal_config(&chat, &planner);
    config.task_meta = live.thread.task_meta.clone();
    app.agent_executions.remember_config(&agent, config);
    let session = register(&app, live).await;

    let rebind: Hook = {
        let (gcx, successor) = (app.gcx.clone(), successor.clone());
        Arc::new(move || {
            let (gcx, task, successor) = (gcx.clone(), task.clone(), successor.clone());
            async move {
                storage::update_board_atomic(gcx.clone(), &task, |board| {
                    board.transfer_owner(&successor, 2);
                    Ok(())
                })
                .await
                .unwrap();
                assert_eq!(custody::rebind_task_agents(gcx, &task).await.unwrap(), 1);
            }
            .boxed()
        })
    };
    let _hook = hook_installation(&session, point, rebind).await;
    let request = send_text(&app, &session, &mut provider, "hello").await;
    assert_governed_prompt_only(&request, GOVERNING_PROMPT);
    let live = session.lock().await;
    assert_eq!(
        live.thread
            .task_meta
            .as_ref()
            .unwrap()
            .planner_chat_id
            .as_ref(),
        Some(&successor)
    );
    assert!(live.runtime.interruption.is_none());
}

#[tokio::test]
async fn a_setting_edit_between_the_decision_and_dispatch_never_fails_the_turn() {
    let (_temp, app, workspace) = fixture().await;
    write_mode(&workspace, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    publish(&app).await;
    let mut provider = provider(&app, "r5-identity").await;
    let session = chat(
        &app,
        "r5-identity",
        GOVERNED_MODE,
        &provider.model_id,
        false,
        Some(&workspace),
    )
    .await;
    let edited = Arc::new(AtomicUsize::new(0));
    let hook: Hook = {
        let (session, workspace, edited) = (session.clone(), workspace.clone(), edited.clone());
        Arc::new(move || {
            let (session, workspace, edited) = (session.clone(), workspace.clone(), edited.clone());
            async move {
                if edited.fetch_add(1, Ordering::SeqCst) == 0 {
                    let mut live = session.lock().await;
                    // Neither selects the governing policy: the chat's project root still decides
                    // its scope, and project information only shapes a head not yet installed.
                    live.thread.include_project_info = true;
                    live.admission_scope = Some(ModeScope::Project(workspace.clone()));
                }
            }
            .boxed()
        })
    };
    let _hook = hook_installation(&session, Point::BeforeDispatch, hook).await;
    let turn = spawn_turn(&app, &session).await;
    let request = next_request_without_stopping(&session, &mut provider, "Send").await;
    finish(turn).await;
    assert!(edited.load(Ordering::SeqCst) >= 1, "the edit never ran");
    assert_governed_prompt_only(&request, GOVERNING_PROMPT);
}

// ---- Item 6: a live chat's catalog never falls back to the active project ----

#[tokio::test]
async fn a_chat_whose_scope_is_unknown_is_never_offered_the_active_projects_tools() {
    let (_temp, app, a, b) = two_projects().await;
    write_mode_with_tools(&a, "r5_scoped_tools", GOVERNING_PROMPT, &["tree"]);
    write_mode_with_tools(&b, "r5_scoped_tools", GOVERNING_PROMPT, &["cat"]);
    invalidate_all_registry_caches(app.gcx.clone()).await;
    publish(&app).await;
    // Published while its lock is held: its scope cannot be known without waiting.
    let (_session, _held) = register_locked(
        &app,
        new_session("r5-unknown-scope", "r5_scoped_tools", "", false, Some(&b)),
    )
    .await;
    let thread = ThreadParams {
        id: "r5-unknown-scope".into(),
        mode: "r5_scoped_tools".into(),
        ..Default::default()
    };
    let catalog = tokio::time::timeout(
        TIMEOUT,
        crate::tools::tools_list::chat_execution_catalog_with_intent(
            &app,
            &thread,
            None,
            None,
            refact_runtime_api::ToolCatalogIntent::Policy,
        ),
    )
    .await
    .expect("a catalog for a chat whose scope is unknown waited for its lock");
    assert!(
        !catalog_names(&catalog).contains("tree"),
        "a B chat was offered the active project's tools: {:?}",
        catalog_names(&catalog)
    );
}

#[tokio::test]
async fn availability_uses_the_captured_allowance_while_the_session_is_held() {
    let (_temp, app, workspace) = fixture().await;
    write_mode_with_tools(
        &workspace,
        GOVERNED_MODE,
        "%CODE_MODE%",
        &["python", "cat", "tree"],
    );
    publish(&app).await;
    let session = register(
        &app,
        new_session(
            "final-render-held",
            GOVERNED_MODE,
            "",
            false,
            Some(&workspace),
        ),
    )
    .await;
    let thread = session.lock().await.thread.clone();
    let catalog = app
        .tool_registry
        .acquire_tool_catalog(GOVERNED_MODE, None, None)
        .await;
    let allowed = vec!["python".to_owned(), "tree".to_owned()];
    let scope = ModeScope::Project(workspace);
    let view = request_view(&app, &thread, &thread.id, true, &catalog, allowed, &scope).await;
    let _held = session.lock().await;
    let notice = view.availability.next_notice(&[]).expect("restricted run must explain availability");
    assert_eq!(notice.role, "cd_instruction");
    assert!(view.availability.names.contains("python") && view.availability.names.contains("tree"));
    assert!(!view.availability.names.contains("cat"));
    assert!(notice.content.content_text_only().starts_with("## Tool availability\nAvailable tools: "));
}

#[test]
fn final_render_never_substitutes_foreign_literal_instructions() {
    let python = crate::chat::prompt_snippets::python_tool_instructions(&Default::default(), false, false);
    let installed = format!("First rule.\n{}\nLast rule.", python.trim_end());
    assert!(!sent_generated_head(&installed, "First rule.\nforeign rule\nLast rule."));
    assert!(!sent_generated_head(&installed, &installed.replace("Last rule.", "Foreign rule.")));
    assert!(!sent_generated_head("%CODE_MODE%", ""));
}

#[tokio::test]
async fn publication_preserves_sent_mode_context_while_rebuild_refreshes_it() {
    let current_availability = |request: &Value| -> HashSet<String> {
        let messages = transcript(request);
        messages.iter().rev().find_map(|(role, text)| {
            (role == "user").then(|| text.strip_prefix("## Tool availability\n")).flatten()
        })
        .and_then(|notice| notice.strip_prefix("Available tools: "))
        .and_then(|line| line.strip_suffix('.'))
        .unwrap_or_else(|| panic!("missing named tool availability in {request}"))
        .split(", ").map(str::to_owned).collect()
    };
    const PROMPT: &str =
        "Literal governing instruction before.\n%CODE_MODE%\nLiteral governing instruction after.";
    let (_temp, app, workspace) = fixture().await;
    write_mode_with_tools(
        &workspace,
        GOVERNED_MODE,
        PROMPT,
        &["python", "cat", "tree"],
    );
    publish(&app).await;
    let mut provider = provider_with(&app, "mixed-frozen-head", true).await;
    let new_chat = |id| {
        let mut session = new_session(id, GOVERNED_MODE, &provider.model_id, false, Some(&workspace));
        session.active_command.allowed_tools = vec!["cat".into(), "tree".into()];
        session
    };
    let session = register(&app, new_chat("mixed-head")).await;
    let fresh = new_chat("mixed-head-new");
    let first = send_text(&app, &session, &mut provider, "first message").await;
    assert_runtime_instruction(&first, "Literal governing instruction before.");
    assert_runtime_instruction(&first, "Literal governing instruction after.");
    assert!(!first.to_string().contains("%CODE_MODE%"), "{first}");
    assert!(available_names(&first).contains("cat"), "{first}");
    let original = {
        let live = session.lock().await;
        assert!(live.thread.sent_provider_history.is_some());
        let prefix = live.thread.frozen_request_prefix.clone().unwrap();
        assert_eq!(prefix.system_prompt.as_deref(), Some(crate::chat::prompts::BASE_SYSTEM_PROMPT));
        prefix
    };
    // A publication changes fresh mode context and live grants, not the sent prefix.
    const REVISED: &str = "Revised literal governing instruction.";
    write_mode_with_tools(&workspace, GOVERNED_MODE, REVISED, &["tree"]);
    invalidate_all_registry_caches(app.gcx.clone()).await;
    publish(&app).await;

    let second = send_text(&app, &session, &mut provider, "second message").await;
    let first_messages = first["messages"].as_array().unwrap();
    let second_messages = second["messages"].as_array().unwrap();
    assert_eq!(&second_messages[..first_messages.len()], first_messages, "publication rewrote the sent prefix");
    assert!(!second.to_string().contains(REVISED), "{second}");
    assert_eq!(second["tools"], first["tools"]);
    // Notices are append-only: the old grant stays in the prefix, but the most
    // recent notice must advertise the live grant, not the first notice's grant.
    let live_names = current_availability(&second);
    assert!(live_names.contains("tree") && !live_names.contains("cat"), "{second}");
    assert_eq!(
        session.lock().await.thread.frozen_request_prefix.as_ref(),
        Some(&original)
    );

    rebuild(&app, &session).await;
    let rebuilt = send_text(&app, &session, &mut provider, "after rebuilding").await;
    let fresh = register(&app, fresh).await;
    let fresh = send_text(&app, &fresh, &mut provider, "new chat").await;
    for request in [rebuilt, fresh] {
        assert_runtime_instruction(&request, REVISED);
        assert!(!request.to_string().contains("Literal governing instruction before."), "{request}");
        assert_eq!(current_availability(&request), live_names, "{request}");
        assert_eq!(request["tools"], first["tools"]);
    }
}

#[tokio::test]
async fn final_render_refuses_a_changed_sent_literal_until_explicit_rebuild() {
    mismatched_sent_literal("tampered-at-render", false).await;
}

#[tokio::test]
async fn final_render_refuses_a_sent_literal_swapped_after_the_decision() {
    mismatched_sent_literal("tampered-at-dispatch", true).await;
}

#[tokio::test]
async fn final_render_refusal_never_clears_a_newer_or_nonempty_draft() {
    let mut live = ChatSession::new("draft-ownership".into());
    let (old, _) = live.start_stream().unwrap();
    live.discard_draft_for_pause();
    let (new, _) = live.start_stream().unwrap();
    let timestamp = Some(std::time::Instant::now());
    live.stream_started_at = timestamp;
    refuse_unsent_draft(&mut live, &old);
    assert_eq!(live.draft_message.as_ref().unwrap().message_id, new);
    assert_eq!(live.runtime.state, SessionState::Generating);
    assert_eq!(live.stream_started_at, timestamp);

    live.draft_message.as_mut().unwrap().reasoning_content = Some("accepted output".into());
    refuse_unsent_draft(&mut live, &new);
    assert_eq!(
        live.draft_message
            .as_ref()
            .unwrap()
            .reasoning_content
            .as_deref(),
        Some("accepted output")
    );
    assert_eq!(live.stream_started_at, timestamp);
    assert_eq!(live.runtime.state, SessionState::Generating);
}

async fn mismatched_sent_literal(id: &str, after_decision: bool) {
    const LITERAL: &str = "Keep the governing literal.";
    let (_temp, app, workspace) = fixture().await;
    write_mode_with_tools(
        &workspace,
        GOVERNED_MODE,
        &format!("{LITERAL}\n%CODE_MODE%"),
        &["python", "cat"],
    );
    publish(&app).await;
    let mut provider = provider_with(&app, id, true).await;
    let live = new_session(id, GOVERNED_MODE, &provider.model_id, false, Some(&workspace));
    let session = register(&app, live).await;
    let first = send_text(&app, &session, &mut provider, "first message").await;
    let sent = governing_system_prompt(&first);
    assert_runtime_instruction(&first, LITERAL);
    let (checkpoint, tampered, installed) = {
        let mut live = session.lock().await;
        let checkpoint = live.thread.sent_provider_history.clone().unwrap();
        let mut tampered = live.thread.frozen_request_prefix.clone().unwrap();
        assert_eq!(tampered.system_prompt.as_deref(), Some(sent.as_str()));
        tampered.system_prompt = Some(format!("{sent}\nForeign literal."));
        if !after_decision {
            live.thread.frozen_request_prefix = Some(tampered.clone());
        }
        live.add_message(ChatMessage::new("user".into(), "second message".into()));
        (checkpoint, tampered, live.messages[0].content.clone())
    };
    let hook = if after_decision {
        let change: Hook = {
            let (session, tampered) = (session.clone(), tampered.clone());
            Arc::new(move || {
                let (session, tampered) = (session.clone(), tampered.clone());
                async move { session.lock().await.thread.frozen_request_prefix = Some(tampered) }
                    .boxed()
            })
        };
        Some(hook_installation(&session, Point::BeforeDispatch, change).await)
    } else {
        None
    };
    finish(spawn_turn(&app, &session).await).await;
    drop(hook);
    assert_eq!(
        provider.connections.load(Ordering::SeqCst),
        1,
        "a second request reached the provider despite the changed literal"
    );
    assert!(provider.requests.try_recv().is_err());
    {
        let live = session.lock().await;
        let recovery = live.recovery_status(&app.gcx);
        assert_eq!(recovery.code, Some(RecoveryCode::ContextRebuildRequired));
        assert_eq!(recovery.delivery_state, DeliveryState::KnownUnsent);
        assert!(!recovery.safe_retry, "changing a frozen head requires explicit rebuild");
        assert!(
            live.runtime.pause_reasons.is_empty(),
            "this is not a Force/Continue decision"
        );
        assert_eq!(
            live.thread.sent_provider_history.as_ref(),
            Some(&checkpoint)
        );
        assert_eq!(live.thread.frozen_request_prefix.as_ref(), Some(&tampered));
        assert_eq!(live.messages[0].content, installed);
        assert!(live.draft_message.is_none() && live.draft_usage.is_none());
        assert!(live.stream_started_at.is_none());
        assert!(live.command_queue.is_empty() && live.pending_deliveries_for_snapshot().is_empty());
        assert!(
            live.runtime.recovery.is_none(),
            "governance refusal entered provider recovery"
        );
        assert!(
            live.review_readiness_pending.is_none() && live.verifier_readiness_pending.is_none()
        );
    }

    // A committed context rebuild discards the conflicting checkpoint, not the installed rules.
    rebuild(&app, &session).await;
    session
        .lock()
        .await
        .add_message(ChatMessage::new("user".into(), "after rebuilding".into()));
    finish(spawn_turn(&app, &session).await).await;
    let rebuilt = provider
        .requests
        .try_recv()
        .expect("rebuilt Send did not reach the provider");
    assert_runtime_instruction(&rebuilt, LITERAL);
    assert_eq!(governing_system_prompt(&rebuilt), sent);
    assert_eq!(provider.connections.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn final_authority_rejects_model_change_before_recapture() {
    let (_temp, app, root) = fixture().await;
    write_mode(&root, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    publish(&app).await;
    let provider = provider(&app, "p5-model-fence").await;
    // The configured default resolves to the same valid endpoint; the command changes the
    // model selection without requiring another provider to be installed.
    let session = chat(&app, "p5-model-fence", GOVERNED_MODE, "", false, Some(&root)).await;
    let hook: Hook = {
        let (session, model) = (session.clone(), provider.model_id.clone());
        Arc::new(move || {
            let (session, model) = (session.clone(), model.clone());
            async move { session.lock().await.thread.model = model; }.boxed()
        })
    };
    let _hook = hook_installation(&session, Point::BeforeThreadRecapture, hook).await;
    finish(spawn_turn(&app, &session).await).await;
    assert_eq!(session.lock().await.thread.model, provider.model_id);
    assert_eq!(provider.connections.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn final_authority_rejects_scope_or_head_change_after_prepare() {
    let (_temp, app, a, b) = two_projects().await;
    let provider = provider(&app, "p5-final-scope").await;
    for (id, move_scope) in [("p5-final-scope", true), ("p5-final-head", false)] {
        let session = chat(&app, id, GOVERNED_MODE, &provider.model_id, false, Some(&a)).await;
        let changed = Arc::new(AtomicUsize::new(0));
        let hook: Hook = {
            let (session, changed, b) = (session.clone(), changed.clone(), b.clone());
            Arc::new(move || {
                let (session, changed, b) = (session.clone(), changed.clone(), b.clone());
                async move {
                    let mut live = session.lock().await;
                    if move_scope {
                        live.work_project_root = Some(b);
                    } else {
                        assert_eq!(live.messages[0].role, "system");
                        live.messages[0].content = ChatContent::SimpleText("post-prepare repair".into());
                    }
                    changed.fetch_add(1, Ordering::SeqCst);
                }.boxed()
            })
        };
        let _hook = hook_installation(&session, Point::AfterPrepare, hook).await;
        let before = provider.connections.load(Ordering::SeqCst);
        finish(spawn_turn(&app, &session).await).await;
        assert_eq!(changed.load(Ordering::SeqCst), 1);
        assert_eq!(provider.connections.load(Ordering::SeqCst), before, "stale request: {id}");
    }
}

#[tokio::test]
async fn final_authority_mixers_use_their_committed_scope_under_held_loads() {
    let (_temp, app, a, b) = two_projects().await;
    for mode in ["setup", "configurator"] {
        write_mode_with_tools(&a, mode, FOREIGN_PROMPT, &["tree"]);
        write_mode_with_tools(&b, mode, GOVERNING_PROMPT, &["cat"]);
    }
    invalidate_all_registry_caches(app.gcx.clone()).await;
    publish(&app).await;
    let mut provider = provider_with(&app, "p5-scoped-mixers", true).await;
    let scope = ModeScope::Project(b.clone());
    assert!(crate::yaml_configs::mode_scope::committed_mode_config(
        &app.gcx, &scope, "setup", Some(&provider.model_id),
    ).await.is_some());
    app.gcx.committed_registries.settle().await;
    invalidate_customization_caches(&app.gcx, false);
    let held_a = hold_registry_loads(&app.gcx, &a);
    let held_b = hold_registry_loads(&app.gcx, &b);
    for mode in ["setup", "configurator"] {
        let id = format!("p5-scoped-mixer-{mode}");
        let session = chat(&app, &id, mode, &provider.model_id, false, Some(&b)).await;
        session.lock().await.active_command.allowed_tools = vec!["cat".into(), "tree".into()];
        let turn = spawn_turn(&app, &session).await;
        let request = next_request_without_stopping(&session, &mut provider, &id).await;
        assert_runtime_instruction(&request, GOVERNING_PROMPT);
        assert!(!request.to_string().contains(FOREIGN_PROMPT), "{request}");
        let names = available_names(&request);
        assert!(names.contains("cat") && !names.contains("tree"), "{names:?}");
        finish(turn).await;
    }
    held_a.close();
    held_b.close();
}

#[tokio::test]
async fn final_authority_mixers_replace_fresh_and_restored_empty_heads() {
    let (_temp, app, root) = fixture().await;
    for mode in ["setup", "configurator"] {
        write_mode(&root, mode, GOVERNING_PROMPT, &[]);
    }
    publish(&app).await;
    let mut provider = provider(&app, "p5-empty-mixers").await;
    for mode in ["setup", "configurator"] {
        for restored in [false, true] {
            let id = format!("p5-empty-{mode}-{restored}");
            let mut live = new_session(&id, mode, &provider.model_id, false, Some(&root));
            if restored {
                answered_history(&mut live, Some(""));
            } else {
                live.add_message(ChatMessage::new("system".into(), "".into()));
            }
            live.add_message(ChatMessage::new("user".into(), "hello".into()));
            let session = register(&app, live).await;
            let turn = spawn_turn(&app, &session).await;
            let request = next_request_without_stopping(&session, &mut provider, &id).await;
            assert_runtime_instruction(&request, GOVERNING_PROMPT);
            finish(turn).await;
        }
    }
}

#[tokio::test]
async fn provider_admission_refuses_changed_scope_head_model_and_mode() {
    let (_temp, app, a, b) = two_projects().await;
    let provider = provider(&app, "p5-provider-authority").await;
    for changed in ["scope", "head", "model", "mode"] {
        let id = format!("p5-provider-authority-{changed}");
        let session = chat(&app, &id, GOVERNED_MODE, &provider.model_id, false, Some(&a)).await;
        let entries = Arc::new(AtomicUsize::new(0));
        let hook: Hook = {
            let (session, b, entries) = (session.clone(), b.clone(), entries.clone());
            Arc::new(move || {
                let (session, b, entries) = (session.clone(), b.clone(), entries.clone());
                async move {
                    let mut live = session.lock().await;
                    match changed {
                        "scope" => live.work_project_root = Some(b),
                        "head" => {
                            assert_eq!(live.messages[0].role, "system");
                            live.messages[0].content = ChatContent::SimpleText("late repair".into());
                        }
                        "model" => live.thread.model = "different-model".into(),
                        "mode" => live.thread.mode = "ask".into(),
                        _ => unreachable!(),
                    }
                    entries.fetch_add(1, Ordering::SeqCst);
                }
                .boxed()
            })
        };
        let _hook = hook_installation(&session, Point::BeforeProviderAdmission, hook).await;
        finish(spawn_turn(&app, &session).await).await;
        assert_eq!(entries.load(Ordering::SeqCst), 1, "hook did not run for {changed}");
        assert_eq!(provider.connections.load(Ordering::SeqCst), 0, "{changed} sent");
    }
}

#[tokio::test]
async fn provider_admission_refuses_changed_or_missing_sent_head_without_connecting() {
    for remove in [false, true] {
        let (_temp, app, root) = fixture().await;
        write_mode(&root, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
        publish(&app).await;
        let id = if remove { "missing-sent-head-at-admission" } else { "changed-sent-head-at-admission" };
        let mut provider = provider(&app, id).await;
        let session = chat(&app, id, GOVERNED_MODE, &provider.model_id, false, Some(&root)).await;
        let _first = send_text(&app, &session, &mut provider, "first message").await;
        session.lock().await.add_message(ChatMessage::new("user".into(), "second message".into()));
        let entries = Arc::new(AtomicUsize::new(0));
        let hook: Hook = {
            let (session, entries) = (session.clone(), entries.clone());
            Arc::new(move || {
                let (session, entries) = (session.clone(), entries.clone());
                async move {
                    let mut live = session.lock().await;
                    assert!(live.thread.sent_provider_history.is_some());
                    let frozen = live.thread.frozen_request_prefix.as_mut().unwrap();
                    assert!(frozen.system_prompt.is_some());
                    frozen.system_prompt = (!remove).then(|| "Different sent head".to_owned());
                    entries.fetch_add(1, Ordering::SeqCst);
                }.boxed()
            })
        };
        let _hook = hook_installation(&session, Point::BeforeProviderAdmission, hook).await;
        finish(spawn_turn(&app, &session).await).await;
        assert_eq!(entries.load(Ordering::SeqCst), 1, "physical admission seam was not reached");
        assert_eq!(provider.connections.load(Ordering::SeqCst), 1, "stale second request connected (remove={remove})");
        assert!(provider.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn provider_admission_auxiliary_check_never_initializes_or_replaces_sent_head() {
    use crate::chat::generation::{ProviderGovernance, SENT_HEAD_CHANGED};

    let (_temp, app, root) = fixture().await;
    write_mode(&root, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    publish(&app).await;
    let mut provider = provider(&app, "auxiliary-sent-head").await;
    let session = register(&app, new_session("auxiliary-sent-head", GOVERNED_MODE, &provider.model_id, false, Some(&root))).await;
    send_text(&app, &session, &mut provider, "first message").await;
    let owner = Arc::downgrade(&session);
    let (present, absent, checkpoint, system_prompt) = {
        let mut live = session.lock().await;
        let present = ProviderGovernance::capture(&live).unwrap().resolve(&app.gcx);
        let checkpoint = live.thread.sent_provider_history.take().unwrap();
        let absent = ProviderGovernance::capture(&live).unwrap().resolve(&app.gcx);
        let prompt = live.thread.frozen_request_prefix.as_ref().unwrap().system_prompt.clone().unwrap();
        (present, absent, checkpoint, prompt)
    };
    absent.verify_unsent(&app.gcx, &owner).await.unwrap();
    {
        let mut live = session.lock().await;
        live.thread.sent_provider_history = Some(checkpoint);
    }
    absent.verify_unsent(&app.gcx, &owner).await.unwrap();
    present.verify_unsent(&app.gcx, &owner).await.unwrap();
    session.lock().await.thread.frozen_request_prefix.as_mut().unwrap().system_prompt = None;
    absent.verify_unsent(&app.gcx, &owner).await.unwrap();
    assert_eq!(present.verify_unsent(&app.gcx, &owner).await.unwrap_err(), SENT_HEAD_CHANGED);
    session.lock().await.thread.frozen_request_prefix.as_mut().unwrap().system_prompt = Some(system_prompt);
    present.verify_unsent(&app.gcx, &owner).await.unwrap();
}

#[tokio::test]
async fn provider_admission_allows_an_equivalent_scope_binding() {
    let (_temp, app, root) = fixture().await;
    write_mode(&root, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    publish(&app).await;
    let mut provider = provider(&app, "p5-provider-same-scope").await;
    let session = chat(
        &app, "p5-provider-same-scope", GOVERNED_MODE, &provider.model_id, false, Some(&root),
    )
    .await;
    let hook: Hook = {
        let session = session.clone();
        Arc::new(move || {
            let (session, root) = (session.clone(), root.clone());
            async move {
                let mut live = session.lock().await;
                live.work_project_root = None;
                live.admission_scope = Some(ModeScope::Project(root));
            }
            .boxed()
        })
    };
    let _hook = hook_installation(&session, Point::BeforeProviderAdmission, hook).await;
    let turn = spawn_turn(&app, &session).await;
    let request = next_request_without_stopping(&session, &mut provider, "equivalent binding").await;
    assert_governed_prompt_only(&request, GOVERNING_PROMPT);
    finish(turn).await;
    assert!(session.lock().await.work_project_root.is_none());
    assert_eq!(provider.connections.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn provider_admission_rechecks_governance_on_the_temperature_retry() {
    let (_temp, app, root) = fixture().await;
    write_mode(&root, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    publish(&app).await;
    for changed in ["none", "installed", "sent", "missing", "owner"] {
        let id = format!("p5-provider-temperature-retry-{changed}");
        let mut provider = provider_with_empty_first_reply(&app, &id, false, true).await;
        let session = chat(&app, &id, GOVERNED_MODE, &provider.model_id, false, Some(&root)).await;
        let entries = Arc::new(AtomicUsize::new(0));
        let hook: Hook = {
            let (app, session, entries) = (app.clone(), session.clone(), entries.clone());
            Arc::new(move || {
                let (app, session, entries) = (app.clone(), session.clone(), entries.clone());
                async move {
                    if entries.fetch_add(1, Ordering::SeqCst) != 1 {
                        return;
                    }
                    let mut live = session.lock().await;
                    assert!(live.thread.sent_provider_history.is_some());
                    match changed {
                        "none" => {}
                        "installed" => {
                            assert_eq!(live.messages[0].role, "system");
                            live.messages[0].content = ChatContent::SimpleText("new retry head".into());
                        }
                        "sent" | "missing" => {
                            let prefix = live.thread.frozen_request_prefix.as_mut().unwrap();
                            assert!(prefix.system_prompt.is_some());
                            prefix.system_prompt = (changed == "sent").then(|| "new sent retry head".into());
                        }
                        "owner" => {
                            let mut replacement = new_session(&live.chat_id, &live.thread.mode, &live.thread.model, false, live.work_project_root.as_deref());
                            replacement.thread = live.thread.clone();
                            replacement.messages = live.messages.clone();
                            drop(live);
                            register(&app, replacement).await;
                        }
                        _ => unreachable!(),
                    }
                }
                .boxed()
            })
        };
        // Exercise the legacy temperature retry rather than the recovery-budget path.
        let disable_budget: Hook = {
            let session = session.clone();
            Arc::new(move || {
                let session = session.clone();
                async move { session.lock().await.recovery_budget = None }.boxed()
            })
        };
        let _setup = hook_installation(&session, Point::AfterPrepare, disable_budget).await;
        let _hook = hook_installation(&session, Point::BeforeProviderAdmission, hook).await;
        let turn = spawn_turn(&app, &session).await;
        let first = next_request_without_stopping(&session, &mut provider, "first attempt").await;
        assert_governed_prompt_only(&first, GOVERNING_PROMPT);
        if changed == "none" {
            let retry = next_request_without_stopping(&session, &mut provider, "temperature retry").await;
            assert_governed_prompt_only(&retry, GOVERNING_PROMPT);
            assert_eq!(retry["temperature"].as_f64(), Some(0.0));
        }
        finish(turn).await;
        assert_eq!(entries.load(Ordering::SeqCst), 2, "retry must reach admission");
        assert_eq!(provider.connections.load(Ordering::SeqCst), if changed == "none" { 2 } else { 1 }, "{changed}");
    }
}
