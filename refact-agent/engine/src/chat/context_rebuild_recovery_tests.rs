use std::collections::HashSet;
use std::sync::Arc;

use tokio::sync::Mutex;

use crate::call_validation::{ChatMessage, ChatToolCall, ChatToolFunction};
use crate::chat::context_rebuild::*;
use crate::chat::types::{ChatSession, CompressionPhase, CompressionReason, SessionState};
use refact_core::active_context::{active_context, make_reconstruction_report, ReconstructionMetadata};

fn msg(id: &str, role: &str, text: &str) -> ChatMessage {
    let mut m = ChatMessage::new(role.into(), text.into());
    m.message_id = id.into();
    m
}

fn call(id: &str, name: &str) -> ChatToolCall {
    ChatToolCall {
        id: id.into(),
        index: None,
        function: ChatToolFunction {
            arguments: "{}".into(),
            name: name.into(),
        },
        tool_type: "function".into(),
        extra_content: None,
        started_at_ms: None,
        completed_at_ms: None,
    }
}

fn assistant_calls(id: &str, text: &str, calls: Vec<ChatToolCall>) -> ChatMessage {
    let mut m = msg(id, "assistant", text);
    m.tool_calls = Some(calls);
    m
}

fn result(id: &str, call_id: &str, text: &str) -> ChatMessage {
    let mut m = msg(id, "tool", text);
    m.tool_call_id = call_id.into();
    m
}

fn with_privacy(mut m: ChatMessage) -> ChatMessage {
    m.extra.insert(
        "privacy".into(),
        serde_json::json!({"files":[{"path":"/p/a.rs","zone":"normal","attribution":"declared"}]}),
    );
    m
}

fn has_unanswered(messages: &[ChatMessage]) -> bool {
    let mut open = HashSet::new();
    for m in messages {
        for c in m.tool_calls.iter().flatten() {
            open.insert(c.id.clone());
        }
        if matches!(m.role.as_str(), "tool" | "diff" | "context_file") {
            open.remove(&m.tool_call_id);
        }
    }
    !open.is_empty()
}

fn field_shape() -> Vec<ChatMessage> {
    let mut v = vec![
        msg("u1", "user", "older question: what is X?"),
        with_privacy(assistant_calls(
            "a1",
            "resuming agent and reading file",
            vec![call("orphan", "agent_resume"), call("done", "cat")],
        )),
        with_privacy(result("r-done", "done", "file body\u{1b}[0m")),
        msg(
            "answer",
            "user",
            r#"{"type":"ask_questions_answer","tool_call_id":"older-question","answers":[{"id":"x","answer":"approved"}]}"#,
        ),
        msg("a2", "assistant", "X is the answer to the older question"),
    ];
    for i in 0..6 {
        v.push(msg(&format!("u{}", i + 2), "user", "next"));
        v.push(msg(&format!("g{i}"), "assistant", "newer generation"));
    }
    v
}

#[test]
fn abandoned_historical_call_gets_failed_unknown_result_and_raw_is_untouched() {
    let raw = field_shape();
    let raw_bytes = serde_json::to_string(&raw).unwrap();
    assert!(has_unanswered(&raw));
    let (normalized, abandoned) = normalize_rebuild_input(&raw, &HashSet::new());
    assert_eq!(serde_json::to_string(&raw).unwrap(), raw_bytes);
    assert!(!has_unanswered(&normalized));
    assert_eq!(abandoned.len(), 1);
    assert_eq!(abandoned[0].tool_call_id, "orphan");
    assert_eq!(abandoned[0].name, "agent_resume");
    assert_eq!(abandoned[0].assistant_message_id, "a1");
    assert_eq!(normalized.len(), raw.len() + 1);
    let synthetic = &normalized[3];
    assert_eq!(synthetic.role, "tool");
    assert_eq!(synthetic.tool_call_id, "orphan");
    assert_eq!(synthetic.tool_failed, Some(true));
    assert_eq!(
        synthetic.content.content_text_only(),
        ABANDONED_OUTCOME_TEXT
    );
    let text = ABANDONED_OUTCOME_TEXT.to_lowercase();
    assert!(text.contains("outcome unknown"));
    assert!(!text.contains("succeeded.") && !text.contains("was never executed"));
    assert_eq!(
        synthetic.extra[ABANDONED_RESULT_EXTRA]["outcome"],
        serde_json::json!("unknown")
    );
    let mut without = normalized.clone();
    without.remove(3);
    assert_eq!(serde_json::to_string(&without).unwrap(), raw_bytes);
    assert_eq!(normalized[1].tool_calls.as_ref().unwrap().len(), 2);
    assert!(normalized[2].content.content_text_only().contains('\u{1b}'));
    assert!(normalized[1].extra.contains_key("privacy"));
}

#[test]
fn current_unresolved_group_still_blocks_even_after_events() {
    let mut raw = field_shape();
    raw.truncate(5);
    raw.push(assistant_calls("latest", "", vec![call("live", "shell")]));
    let mut note = crate::chat::internal_roles::event(
        crate::chat::internal_roles::EventSubkind::SystemNotice,
        "test",
        serde_json::json!({}),
        "notice",
    );
    note.message_id = "ev".into();
    raw.push(note);
    raw.push(msg("sys", "system", "system text"));
    let (normalized, abandoned) = normalize_rebuild_input(&raw, &HashSet::new());
    assert!(has_unanswered(&normalized));
    assert!(normalized.iter().all(|m| m.tool_call_id != "live"));
    assert_eq!(abandoned.len(), 1);
    assert_eq!(abandoned[0].tool_call_id, "orphan");
}

#[test]
fn trailing_user_message_is_not_supersession_evidence() {
    let raw = vec![
        msg("u", "user", "q"),
        assistant_calls("a", "", vec![call("c", "shell")]),
        msg("u2", "user", "still waiting"),
    ];
    let (normalized, abandoned) = normalize_rebuild_input(&raw, &HashSet::new());
    assert!(abandoned.is_empty());
    assert!(has_unanswered(&normalized));
}

#[test]
fn runtime_owned_calls_are_never_reconciled() {
    let raw = field_shape();
    let live: HashSet<String> = ["orphan".to_string()].into();
    let (normalized, abandoned) = normalize_rebuild_input(&raw, &live);
    assert!(abandoned.is_empty());
    assert!(has_unanswered(&normalized));
    let mut s = ChatSession::new("live-owner".into());
    s.pending_questions
        .push(refact_chat_api::PendingQuestionSet {
            tool_call_id: "orphan".into(),
            questions: vec![],
            asked_at_ms: 0,
            status: refact_chat_api::PendingQuestionStatus::Pending,
            answers: vec![],
            resolution_id: None,
            response_protocol_version: refact_chat_api::QUESTION_RESPONSE_PROTOCOL_VERSION,
            response: None,
        });
    assert!(live_tool_call_ids(&s).contains("orphan"));
    s.pending_questions[0].status = refact_chat_api::PendingQuestionStatus::Answered;
    assert!(!live_tool_call_ids(&s).contains("orphan"));
}

#[test]
fn synthetic_ids_are_collision_safe_and_payload_valid() {
    let mut raw = field_shape();
    raw[0].message_id = "abandoned-result-orphan".into();
    raw.push(msg("abandoned-result-orphan-1", "user", "collide"));
    raw.push(msg("tail", "assistant", "done"));
    let (normalized, abandoned) = normalize_rebuild_input(&raw, &HashSet::new());
    let ids: Vec<_> = normalized.iter().map(|m| m.message_id.clone()).collect();
    let unique: HashSet<_> = ids.iter().collect();
    assert_eq!(unique.len(), ids.len());
    assert!(ids.contains(&"abandoned-result-orphan-2".to_string()));
    let notes = rebuild_notes(&normalized, &abandoned);
    let payload = with_abandoned_notes(normalized, notes);
    assert!(make_reconstruction_report(payload, ReconstructionMetadata::default()).is_ok());
}

#[test]
fn unknown_outcome_notice_is_deterministic_and_survives_repeated_rebuilds() {
    let raw = field_shape();
    let (normalized, abandoned) = normalize_rebuild_input(&raw, &HashSet::new());
    let notes = rebuild_notes(&normalized, &abandoned);
    assert_eq!(notes.len(), 1);
    let note_bytes = serde_json::to_string(&notes[0]).unwrap();
    let analyzer_output = vec![msg(
        "cont",
        "user",
        "## Summary\n\nanalyzer dropped everything",
    )];
    let first = with_abandoned_notes(analyzer_output, notes);
    assert_eq!(first.len(), 2);
    assert!(is_abandoned_note(&first[0]));
    assert!(first[0]
        .content
        .content_text_only()
        .contains("Outcome unknown"));
    let report = make_reconstruction_report(first, ReconstructionMetadata::default()).unwrap();

    let mut stored = raw.clone();
    stored.push(report);
    stored.push(msg("later-u", "user", "continue"));
    stored.push(msg("later-a", "assistant", "ok"));
    let restored: Vec<ChatMessage> =
        serde_json::from_str(&serde_json::to_string(&stored).unwrap()).unwrap();
    let second_input = active_context(&restored).unwrap().messages;
    let (second_norm, second_abandoned) = normalize_rebuild_input(&second_input, &HashSet::new());
    assert!(second_abandoned.is_empty());
    let carried = rebuild_notes(&second_norm, &second_abandoned);
    assert_eq!(carried.len(), 1);
    assert_eq!(serde_json::to_string(&carried[0]).unwrap(), note_bytes);
    let second = with_abandoned_notes(vec![msg("cont2", "user", "summary 2")], carried);
    assert_eq!(second.iter().filter(|m| is_abandoned_note(m)).count(), 1);
    assert!(make_reconstruction_report(second, ReconstructionMetadata::default()).is_ok());
    assert_eq!(
        serde_json::to_string(&restored[..raw.len()]).unwrap(),
        serde_json::to_string(&raw).unwrap()
    );
}

#[test]
fn already_noted_calls_are_not_noted_twice_and_analyzer_copies_are_deduplicated() {
    let raw = field_shape();
    let (normalized, abandoned) = normalize_rebuild_input(&raw, &HashSet::new());
    let note = rebuild_notes(&normalized, &abandoned).pop().unwrap();
    let mut source = normalized.clone();
    source.push(note.clone());
    let notes = rebuild_notes(&source, &abandoned);
    assert_eq!(notes.len(), 1);
    let out = with_abandoned_notes(vec![note.clone(), msg("c", "user", "s")], notes);
    assert_eq!(out.iter().filter(|m| is_abandoned_note(m)).count(), 1);
}

#[test]
fn many_abandoned_calls_produce_one_bounded_notice() {
    let mut raw = vec![msg("u", "user", "q")];
    let calls = (0..100).map(|i| call(&format!("c{i}"), "shell")).collect();
    raw.push(assistant_calls("a", "", calls));
    raw.push(msg("a2", "assistant", "moved on"));
    let (_, abandoned) = normalize_rebuild_input(&raw, &HashSet::new());
    assert_eq!(abandoned.len(), 100);
    let note = abandoned_calls_note(&abandoned).unwrap();
    let payload = &note.extra["event"]["payload"];
    assert_eq!(payload["count"], 100);
    assert_eq!(payload["truncated"], true);
    assert_eq!(payload["tool_calls"].as_array().unwrap().len(), 32);
    assert!(note.content.content_text_only().contains("and 68 more"));
}

#[test]
fn routine_skips_are_nonfatal_and_do_not_mark_current_version() {
    for skip in [
        SKIP_SESSION_CHANGED,
        SKIP_CHANGED_DURING_HOOK,
        SKIP_NOT_IDLE,
        SKIP_OTHER_PENDING,
        SKIP_ALREADY_ATTEMPTED,
        SKIP_PENDING_TOOLS,
    ] {
        let mut s = ChatSession::new("skip".into());
        s.add_message(msg("u", "user", "keep"));
        let before = serde_json::to_value(&s.messages).unwrap();
        assert_eq!(
            record_rebuild_failure(&mut s, skip),
            CompactionOutcome::NothingToCompact,
            "{skip}"
        );
        assert_eq!(serde_json::to_value(&s.messages).unwrap(), before);
        assert_ne!(s.runtime.state, SessionState::Error);
        assert!(s.runtime.error.is_none());
        assert!(s.last_rebuild_attempt_version.is_none());
        assert_eq!(s.compression_phase, Some(CompressionPhase::Skipped));
        let expected = if skip == SKIP_PENDING_TOOLS {
            CompressionReason::PendingToolCalls
        } else {
            CompressionReason::SourceChanged
        };
        assert_eq!(s.compression_reason, Some(expected));
    }
}

#[test]
fn genuine_failure_stops_with_redacted_detail() {
    let mut s = ChatSession::new("fail".into());
    let secret = "sk-ant-api03-ABCDEFGHIJKLMNOPQRSTUVWXYZabcdef0123456789";
    let error = format!("provider returned 401: invalid key {secret}");
    assert_eq!(
        record_rebuild_failure(&mut s, &error),
        CompactionOutcome::LlmUnavailable
    );
    assert_eq!(s.runtime.state, SessionState::Error);
    let runtime_error = s.runtime.error.clone().unwrap();
    assert!(runtime_error.starts_with("Context rebuild failed: "));
    assert!(runtime_error.contains("401"), "{runtime_error}");
    assert!(!runtime_error.contains(secret), "{runtime_error}");
    let banner = s.messages.last().unwrap().content.content_text_only();
    assert!(!banner.contains(secret));
    assert_eq!(s.last_rebuild_attempt_version, Some(s.trajectory_version));
    assert!(!is_routine_rebuild_skip(&error));
    assert!(!is_routine_rebuild_skip("disk failed"));
}

fn average_symbol_budget(messages: &[ChatMessage], cap: usize) -> usize {
    let symbols: usize = messages
        .iter()
        .map(refact_agentic::mode_transition::message_symbols)
        .sum();
    let tokens: usize = messages
        .iter()
        .map(|m| crate::tokens::count_text_tokens(None, &m.content.content_text_only()).unwrap())
        .sum();
    cap * symbols / tokens
}

#[test]
fn token_cap_converts_to_symbols_and_reserves_low_density_controls() {
    let dense = "漢".repeat(30_000);
    let mut plan = msg("plan", "plan", &"p ".repeat(20_000));
    plan.extra.insert(
        "plan".into(),
        serde_json::json!({"mode":"agent","version":1,"created_at_ms":0,"supersedes":null}),
    );
    let messages = vec![msg("u", "user", &dense), plan.clone()];
    let plan_symbols = refact_agentic::mode_transition::message_symbols(&plan);
    let plan_tokens =
        crate::tokens::count_text_tokens(None, &plan.content.content_text_only()).unwrap();
    let cap = plan_tokens + 2_000;
    assert!(average_symbol_budget(&messages, cap) < plan_symbols);
    let budget = token_cap_to_symbol_budget(&messages, cap, None);
    assert!(budget > plan_symbols, "{budget} <= {plan_symbols}");
    let total: usize = messages
        .iter()
        .map(refact_agentic::mode_transition::message_symbols)
        .sum();
    assert!(budget < total);
    let source_only = vec![msg("u", "user", &"a".repeat(70_000))];
    let tokens = crate::tokens::count_text_tokens(None, &"a".repeat(70_000)).unwrap();
    let converted = token_cap_to_symbol_budget(&source_only, tokens / 2, None);
    assert!(
        converted > tokens / 2,
        "symbols must exceed tokens for ASCII"
    );
    assert!(converted < 70_000);
    let huge = token_cap_to_symbol_budget(&source_only, usize::MAX / 2, None);
    assert!(huge < 70_000, "budget can never be a no-op");
}

#[tokio::test]
async fn fresh_live_agents_are_reserved_before_source_size_budget_cap() {
    let history = vec![msg("request", "user", &"continue work ".repeat(40))];
    let mut live = crate::chat::internal_roles::event(
        crate::chat::internal_roles::EventSubkind::SystemNotice,
        refact_agentic::mode_transition::LIVE_AGENTS_EVENT_SOURCE,
        serde_json::json!({"agents": [{"agent_id": "bgagent-exact", "task": "retain task detail ".repeat(500)}]}),
        "current live subagent state",
    );
    live.message_id = "live-state".into();
    let mandatory_symbols = refact_agentic::mode_transition::message_symbols(&live)
        + live.extra["event"].to_string().chars().count();
    assert!(token_cap_to_symbol_budget(&history, 20_000, None) < mandatory_symbols);
    let input =
        crate::agentic::mode_transition::replace_live_agents_context(&history, Some(live.clone()));
    let total_symbols = token_cap_to_symbol_budget(&input, 20_000, None);
    assert!(total_symbols > mandatory_symbols);
    let rebuilt = refact_agentic::mode_transition::assemble_reconstruction_with_mandatory(
        &input,
        &refact_agentic::mode_transition::ParsedDecisions::default(),
        "agent",
        &[],
        refact_agentic::mode_transition::TransitionContextBudget {
            previous_symbols: total_symbols * 2,
            total_symbols,
            files_symbols: total_symbols / 2,
            messages_symbols: total_symbols / 2,
            max_images: 0,
        },
        true,
        &Default::default(),
        std::slice::from_ref(&live),
        true,
    )
    .await
    .unwrap();
    let carried = rebuilt
        .iter()
        .find(|message| refact_agentic::mode_transition::is_live_agents_snapshot(message))
        .unwrap();
    assert_eq!(carried.extra, live.extra);
}

#[test]
fn token_cap_scales_down_when_characters_cost_multiple_tokens() {
    let text = "🦀".repeat(10_000);
    let tokens = crate::tokens::count_text_tokens(None, &text).unwrap();
    let symbols = text.chars().count();
    assert!(tokens > symbols);
    let cap = tokens / 4;
    let budget = token_cap_to_symbol_budget(&[msg("u", "user", &text)], cap, None);
    assert_eq!(budget, cap * symbols / tokens);
    assert!(budget < cap);
}

#[tokio::test]
async fn preview_checks_model_without_consuming_runtime_owned_calls() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    gcx.caps_state.write().await.caps = Some(Arc::new(crate::caps::CodeAssistantCaps::default()));
    let mut s = ChatSession::new("preview-owned".into());
    for message in field_shape() {
        s.add_message(message);
    }
    let live_ids = HashSet::from(["orphan".to_string()]);
    let preview = preview_manual_context_rebuild(
        gcx,
        SessionState::Idle,
        false,
        &s.messages,
        &live_ids,
        &s.thread,
        Some("missing-preview-model"),
    )
    .await;
    assert!(!preview.eligible);
    assert!(preview.reason.unwrap().contains("missing-preview-model"));
    assert!(preview.resolved_model.is_none());
}

#[tokio::test]
async fn preview_distinguishes_a_context_operation_from_an_unfinished_tool() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let messages = [
        msg("u", "user", "task"),
        assistant_calls("a", "", vec![call("pending", "shell")]),
    ];
    for (operation_active, expected) in [
        (
            true,
            "Another context operation is pending. Try again after it finishes.",
        ),
        (
            false,
            "A tool call in the current context has no result yet. Resolve the pending tool call before rebuilding.",
        ),
    ] {
        let preview = preview_manual_context_rebuild(
            gcx.clone(),
            SessionState::Idle,
            operation_active,
            &messages,
            &HashSet::new(),
            &Default::default(),
            None,
        )
        .await;
        assert!(!preview.eligible);
        assert_eq!(preview.reason.as_deref(), Some(expected));
    }
}

#[tokio::test]
async fn queued_rebuild_skip_emits_truthful_unapplied_notice_without_requeueing() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let mut s = ChatSession::new("queued-pending".into());
    s.add_message(msg("u", "user", "task"));
    s.add_message(assistant_calls("a", "", vec![call("pending", "shell")]));
    request_rebuild(
        &mut s,
        PendingContextRebuild {
            model: None,
            trigger: "tool-requested".into(),
        },
    )
    .unwrap();
    let session = Arc::new(Mutex::new(s));
    assert!(!drain_pending(gcx, &session).await.unwrap());
    let mut s = session.lock().await;
    assert!(s.pending_context_rebuild.is_none());
    assert_ne!(s.runtime.state, SessionState::Error);
    assert_eq!(s.messages.last().unwrap().message_id, "a");
    assert_eq!(s.pending_deliveries_for_snapshot().len(), 1);
    s.add_message(result("r", "pending", "completed"));
    s.drain_pending_deliveries();
    let notice = s.messages.last().unwrap();
    assert_eq!(notice.extra["event"]["payload"]["applied"], false);
    assert_eq!(
        notice.extra["event"]["payload"]["trigger"],
        "tool-requested"
    );
    assert!(notice
        .content
        .content_text_only()
        .contains("was not applied"));
}

#[test]
fn queued_hook_veto_stays_nonfatal_and_redacts_its_notice() {
    let mut s = ChatSession::new("queued-veto".into());
    status(
        &mut s,
        CompressionPhase::Skipped,
        Some(CompressionReason::PreCompactDenied),
    );
    let secret = "sk-ant-api03-ABCDEFGHIJKLMNOPQRSTUVWXYZabcdef0123456789";
    record_requested_rebuild_skip(
        &mut s,
        "tool-requested",
        &format!("blocked by PreCompact hook: policy denied {secret}"),
    )
    .unwrap();
    assert_ne!(s.runtime.state, SessionState::Error);
    assert!(s.runtime.error.is_none());
    assert_eq!(
        s.compression_reason,
        Some(CompressionReason::PreCompactDenied)
    );
    let notice = s.messages.last().unwrap();
    assert_eq!(notice.extra["event"]["payload"]["applied"], false);
    assert!(!serde_json::to_string(notice).unwrap().contains(secret));
    assert!(record_requested_rebuild_skip(&mut s, "tool-requested", "disk failed").is_err());
}

#[derive(Clone, Copy)]
enum AnalyzerScenario {
    FallbackRetry,
    PruneAfterUnavailableFallback,
    LostBeforeAlternate,
    ContextRejectedThenLost,
    DeniedFallback { launch_source: bool },
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn d10_reconstruction_does_not_try_an_alternate_after_delivery_loss() {
    check_automatic_compression(AnalyzerScenario::LostBeforeAlternate).await;
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn d10_reconstruction_does_not_prune_after_context_rejection_then_loss() {
    check_automatic_compression(AnalyzerScenario::ContextRejectedThenLost).await;
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn automatic_compression_fits_and_retries_like_handoff() {
    check_automatic_compression(AnalyzerScenario::FallbackRetry).await;
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn automatic_compression_prunes_after_a_mixed_analyzer_failure() {
    check_automatic_compression(AnalyzerScenario::PruneAfterUnavailableFallback).await;
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn automatic_compression_does_not_send_files_to_a_denied_analyzer() {
    for launch_source in [false, true] {
        check_automatic_compression(AnalyzerScenario::DeniedFallback {
            launch_source,
        })
        .await;
    }
}

// Reconstruction resolves the analyzer from committed policy in the chat's own scope.
// A bare test context has a cold registry and fails before analyzer selection or dispatch.
async fn compression_fixture() -> (
    tempfile::TempDir,
    Arc<crate::global_context::GlobalContext>,
    crate::yaml_configs::mode_scope::ModeScope,
) {
    use crate::yaml_configs::customization_registry::tests::commit_project_registry;
    use crate::yaml_configs::mode_scope::{committed_subagent_config, ModeScope};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let gcx = crate::global_context::tests::make_test_gcx().await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
    commit_project_registry(&gcx, &root).await;
    let scope = ModeScope::Project(root);
    assert!(committed_subagent_config(&gcx, &scope, "mode_transition", None)
        .await
        .is_some());
    (dir, gcx, scope)
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn automatic_compression_uses_only_the_latest_fresh_provider_usage() {
    use crate::caps::{BaseModelRecord, ChatModelRecord, CodeAssistantCaps};
    use crate::llm::WireFormat;

    let answer = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"<summary>Earlier work reviewed.</summary><handoff_message>Continue the current task.</handoff_message>\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    // An unset cap is 80% of the 64,000 window (51,200): 55,000 reported input
    // compacts there but would not at 90% (57,600) or at the window itself.
    for (label, cap, reported, confirmed, stale, compacts) in [
        ("fresh", Some(30_000), 31_000, true, false, true),
        ("stale", Some(30_000), 31_000, true, true, false),
        ("restored", Some(30_000), 31_000, false, false, false),
        ("default cap", None, 55_000, true, false, true),
        ("below default cap", None, 46_000, true, false, false),
        ("reply crosses cap", Some(30_000), 29_800, true, false, true),
        ("exactly at cap", Some(30_000), 29_600, true, false, false),
        ("only local estimate crosses cap", Some(2_000), 1_000, true, false, false),
        ("no usage on latest reply", Some(2_000), 31_000, false, false, false),
    ] {
        let (_dir, gcx, scope) = compression_fixture().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let model = "test-primary/provider-usage";
        let mut caps = CodeAssistantCaps::default();
        caps.chat_models.insert(
            model.into(),
            Arc::new(ChatModelRecord {
                base: BaseModelRecord {
                    id: model.into(),
                    name: model.into(),
                    endpoint: format!("http://{address}/v1/chat/completions"),
                    wire_format: WireFormat::OpenaiChatCompletions,
                    tokenizer: "fake".into(),
                    n_ctx: 64_000,
                    ..Default::default()
                },
                max_output_tokens: Some(256),
                ..Default::default()
            }),
        );
        caps.defaults.chat_default_model = model.into();
        crate::global_context::tests::install_stamped_caps(
            &gcx,
            Arc::new(caps),
            chrono::Utc::now().timestamp() as u64,
        )
        .await;

        let mut s = ChatSession::new(format!("provider-usage-{label}"));
        s.thread.model = model.into();
        s.thread.mode = "ask".into();
        s.thread.admission_scope = Some(scope.to_admission());
        s.thread.auto_compact_enabled = Some(true);
        s.thread.auto_compression_cap = cap;
        s.thread.frozen_request_prefix = Some(refact_chat_api::FrozenRequestPrefix {
            schema_version: 1,
            code_mode: false,
            created_at: String::new(),
            system_prompt: Some("Be concise.".into()),
            tools_canonical: Some(serde_json::json!([])),
        });
        for i in 0..20 {
            s.add_message(msg(
                &format!("u{i}"),
                "user",
                &"An older discussion. ".repeat(80),
            ));
            let mut reply = msg(
                &format!("a{i}"),
                "assistant",
                &"An older answer. ".repeat(80),
            );
            reply.usage = Some(crate::call_validation::ChatUsage {
                prompt_tokens: 1_000,
                completion_tokens: 400,
                total_tokens: reported + 400,
                cache_read_tokens: Some(reported - 1_000),
                ..Default::default()
            });
            s.add_message(reply);
        }
        if label == "no usage on latest reply" {
            s.add_message(msg("no-usage", "assistant", "The provider sent no count."));
        }
        if confirmed || label == "no usage on latest reply" {
            let last_reply = s.messages.last().unwrap().message_id.clone();
            s.confirm_provider_usage(&last_reply);
        }
        s.add_message(msg("current", "user", "Continue the current task."));
        s.provider_usage_stale = stale;
        let thread = s.thread.clone();
        let pending = s.messages.last().unwrap().clone();
        let session = Arc::new(Mutex::new(s));

        let (calls, server) =
            super::generation_retry_tests::serve_statuses(listener, vec![(200, None, answer)])
                .await;
        let outcome = maybe_auto_compact(gcx, &session, &thread).await;
        server.abort();
        let _ = server.await;

        let session = session.lock().await;
        let expected = if compacts {
            CompactionOutcome::Applied
        } else {
            CompactionOutcome::NothingToCompact
        };
        assert_eq!(outcome, expected, "{label} {:?}", session.runtime.error);
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            usize::from(compacts)
        );
        assert_eq!(
            session
                .messages
                .iter()
                .any(refact_core::active_context::is_reconstruction_report),
            compacts
        );
        if compacts {
            let active = active_context(&session.messages).unwrap();
            let carried = active.messages.last().unwrap();
            assert_eq!(carried.message_id, pending.message_id);
            assert_eq!(
                carried.content.content_text_only(),
                pending.content.content_text_only()
            );
        }
    }
}

async fn check_automatic_compression(scenario: AnalyzerScenario) {
    use crate::caps::{BaseModelRecord, ChatModelRecord, CodeAssistantCaps};
    use crate::llm::WireFormat;
    use refact_core::active_context::parse_reconstruction_report;

    let (_dir, gcx, scope) = compression_fixture().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let primary = "test-primary/compaction";
    let fallback = "test-fallback/compaction";
    let prune = matches!(scenario, AnalyzerScenario::PruneAfterUnavailableFallback);
    let rejected_then_lost = matches!(scenario, AnalyzerScenario::ContextRejectedThenLost);
    let delivery_lost = matches!(scenario, AnalyzerScenario::LostBeforeAlternate) || rejected_then_lost;
    let denied = matches!(scenario, AnalyzerScenario::DeniedFallback { .. });
    let primary_window = if prune || delivery_lost { 8192 } else { 2048 };
    let mut caps = CodeAssistantCaps::default();
    for (model, n_ctx) in [(primary, primary_window), (fallback, 8192)] {
        if (prune || rejected_then_lost) && model == fallback {
            continue;
        }
        caps.chat_models.insert(
            model.into(),
            Arc::new(ChatModelRecord {
                base: BaseModelRecord {
                    id: model.into(),
                    name: model.into(),
                    endpoint: format!("http://{address}/v1/chat/completions"),
                    wire_format: WireFormat::OpenaiChatCompletions,
                    tokenizer: "fake".into(),
                    n_ctx,
                    ..Default::default()
                },
                max_output_tokens: Some(256),
                ..Default::default()
            }),
        );
    }
    caps.defaults.chat_default_model = fallback.into();
    crate::global_context::tests::install_stamped_caps(
        &gcx,
        Arc::new(caps),
        chrono::Utc::now().timestamp() as u64,
    )
    .await;

    if denied {
        crate::privacy::save_privacy_policy(gcx.clone(), refact_privacy::PrivacyPolicy {
            zones: vec![
                refact_privacy::Zone {
                    name: "restricted".into(),
                    patterns: vec!["analyzer-private.txt".into()],
                    send_to: vec!["test-primary".into()],
                },
                refact_privacy::Zone {
                    name: "normal".into(),
                    patterns: vec!["*".into()],
                    send_to: vec!["*".into()],
                },
            ],
            ..Default::default()
        }).await.unwrap();
    }
    let mut s = ChatSession::new("auto-compaction-analyzer-fallback".into());
    s.thread.model = primary.into();
    s.thread.mode = "ask".into();
    s.thread.admission_scope = Some(scope.to_admission());
    s.thread.auto_compact_enabled = Some(true);
    s.thread.frozen_request_prefix = Some(refact_chat_api::FrozenRequestPrefix {
        schema_version: 1,
        code_mode: false,
        created_at: String::new(),
        system_prompt: Some("Be concise.".into()),
        tools_canonical: Some(serde_json::json!([])),
    });
    for i in 0..20 {
        s.add_message(msg(
            &format!("u{i}"),
            "user",
            &"An older discussion. ".repeat(80),
        ));
        s.add_message(msg(
            &format!("a{i}"),
            "assistant",
            &"An older answer. ".repeat(80),
        ));
    }
    let last_reply = s.messages.last_mut().unwrap();
    last_reply.usage = Some(crate::call_validation::ChatUsage {
        prompt_tokens: primary_window,
        completion_tokens: 1,
        total_tokens: primary_window + 1,
        ..Default::default()
    });
    let last_reply_id = last_reply.message_id.clone();
    s.confirm_provider_usage(&last_reply_id);
    if rejected_then_lost {
        s.add_message(msg("prunable", "context_file", "Context artifact eligible for pruning."));
    }
    if prune || denied {
        let mut file = msg("source-file", "context_file", "");
        let name = if prune {
            "artifact.txt".to_owned()
        } else {
            "analyzer-private.txt".to_owned()
        };
        let files: Vec<_> = (0..if prune { 1000 } else { 1 })
            .map(|idx| {
                serde_json::from_value(serde_json::json!({
                    "file_name": if prune { format!("{idx}-{name}") } else { name.clone() },
                    "file_content": "File context.", "line1": 1, "line2": 1,
                }))
                .unwrap()
            })
            .collect();
        if prune {
            // One removable artifact with a large reference list, not 1,000 prune rounds.
            file.content = crate::call_validation::ChatContent::SimpleText(
                serde_json::to_string(&files).unwrap(),
            );
        } else {
            if matches!(
                scenario,
                AnalyzerScenario::DeniedFallback {
                    launch_source: true
                }
            ) {
                file.content =
                    crate::call_validation::ChatContent::SimpleText("File context.".into());
                file.extra.insert(
                    "launch_context_source".into(),
                    serde_json::json!({
                        "type": "task_doc", "path": name,
                    }),
                );
            } else {
                file.content = crate::call_validation::ChatContent::ContextFiles(files);
            }
            file.preserve = Some(true);
        }
        s.add_message(file);
    }
    s.add_message(msg("current", "user", "Continue the current task."));
    let archived = serde_json::to_value(&s.messages).unwrap();
    let thread = s.thread.clone();
    let session = Arc::new(Mutex::new(s));

    let context_rejection = (
        400,
        None,
        r#"{"error":{"message":"context_length_exceeded: maximum context length exceeded","code":"context_length_exceeded"}}"#,
    );
    let answer = (200, None, concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"<summary>Earlier work reviewed.</summary><handoff_message>Continue the current task.</handoff_message>\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    ));
    let (responses, expected_calls) = match scenario {
        AnalyzerScenario::FallbackRetry => (vec![context_rejection, answer], 2),
        AnalyzerScenario::PruneAfterUnavailableFallback => (vec![answer], 1),
        AnalyzerScenario::LostBeforeAlternate => (vec![(200, None, ""), answer], 1),
        AnalyzerScenario::ContextRejectedThenLost => (vec![context_rejection, (200, None, ""), answer], 2),
        AnalyzerScenario::DeniedFallback {
            ..
        } => (vec![answer], 0),
    };
    let (calls, server) = super::generation_retry_tests::serve_statuses(listener, responses).await;
    let applied = maybe_auto_compact(gcx, &session, &thread).await;
    server.abort();
    let _ = server.await;

    let session = session.lock().await;
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        expected_calls,
        "{applied:?}: {:?}",
        session.runtime.error
    );
    if denied || delivery_lost {
        assert_eq!(applied, CompactionOutcome::LlmUnavailable);
        if denied {
            let error = session.runtime.error.as_deref().unwrap();
            assert!(
                error.contains("Filename privacy rules do not allow test-fallback")
                    && error.contains("analyzer-private.txt"),
                "expected the fallback analyzer's filename privacy refusal, got: {error}"
            );
        }
        if delivery_lost {
            assert_eq!(session.runtime.error.as_deref(), Some(concat!(
                "Context rebuild failed: ", "Provider delivery is unknown; generation interrupted",
            )));
        }
        assert!(!session
            .messages
            .iter()
            .any(refact_core::active_context::is_reconstruction_report));
        return;
    }
    assert_eq!(
        applied,
        CompactionOutcome::Applied,
        "{:?}",
        session.runtime.error
    );
    assert_eq!(session.thread.model, primary);
    let (report, old_messages) = session.messages.split_last().unwrap();
    let metadata = parse_reconstruction_report(report).unwrap().metadata;
    assert_eq!(
        metadata.model.as_deref(),
        Some(if prune { primary } else { fallback })
    );
    assert_eq!(metadata.trigger.as_deref(), Some("automatic"));
    assert_eq!(serde_json::to_value(old_messages).unwrap(), archived);
    let active = active_context(&session.messages).unwrap();
    assert!(active.messages.iter().any(|message| message
        .content
        .content_text_only()
        .contains("Earlier work reviewed.")));
}

#[tokio::test]
async fn apply_proceeds_past_live_question_and_abandoned_call_without_mutating_history() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    for owned in [true, false] {
        let mut s = ChatSession::new(format!("apply-{owned}"));
        for m in field_shape() {
            s.add_message(m);
        }
        if owned {
            s.pending_questions
                .push(refact_chat_api::PendingQuestionSet {
                    tool_call_id: "orphan".into(),
                    questions: vec![],
                    asked_at_ms: 0,
                    status: refact_chat_api::PendingQuestionStatus::Pending,
                    answers: vec![],
                    resolution_id: None,
                    response_protocol_version: refact_chat_api::QUESTION_RESPONSE_PROTOCOL_VERSION,
                    response: None,
                });
        }
        let before = serde_json::to_string(&s.messages).unwrap();
        let session = Arc::new(Mutex::new(s));
        let error = rebuild_session(
            gcx.clone(),
            &session,
            PendingContextRebuild {
                model: None,
                trigger: "manual".into(),
            },
            None,
            true,
        )
        .await
        .unwrap_err();
        assert_ne!(error, SKIP_PENDING_TOOLS);
        let s = session.lock().await;
        assert_eq!(serde_json::to_string(&s.messages).unwrap(), before);
        assert!(!compression_attempt_active(&s));
    }
}
