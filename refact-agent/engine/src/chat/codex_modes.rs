use chrono::{DateTime, TimeDelta, Utc};
use refact_core::provider_types::CodexTurnBudget;
use refact_llm::adapters::openai_responses::CODEX_ENDPOINT;
use refact_llm::codex::{CodexMode, TurnNotice};

use super::types::ThreadParams;
use crate::call_validation::{ChatMessage, ReasoningEffort};
use crate::caps::ChatModelRecord;
use crate::llm::WireFormat;

pub(crate) fn supported(model: &ChatModelRecord) -> bool {
    model.base.wire_format == WireFormat::OpenaiResponses
        && model.base.endpoint == CODEX_ENDPOINT
        && super::stream_core::is_openai_codex_chatgpt_backend(&model.base)
        && model.supports_tools
        && model.live_fields.codex_reasoning.is_some()
}

pub(super) fn selected(thread: &ThreadParams) -> Option<CodexMode> {
    thread
        .reasoning_effort
        .as_deref()
        .and_then(CodexMode::selection)
}

pub(super) fn validate(thread: &ThreadParams, model: &ChatModelRecord) -> Result<(), String> {
    let Some(mode) = selected(thread) else {
        return Ok(());
    };
    let effort = thread.reasoning_effort.as_deref().unwrap_or_default();
    if !super::draft_settings::ordinary_thread(thread)
        || matches!(thread.mode.as_str(), "task_agent" | "task_planner")
        || !supported(model)
        || !model
            .reasoning_effort_options
            .as_ref()
            .is_some_and(|options| options.iter().any(|value| value == effort))
        || !model
            .live_fields
            .reasoning_effort_options
            .as_ref()
            .is_some_and(|options| options.iter().any(|value| value == effort))
    {
        return Err(format!("{effort} requires a root chat and a Codex model advertising that mode. Select another effort."));
    }
    if mode == CodexMode::Ultra {
        ultra_effort(model)?;
    }
    Ok(())
}

pub(super) fn ultra_effort(model: &ChatModelRecord) -> Result<ReasoningEffort, String> {
    let options = model
        .reasoning_effort_options
        .as_deref()
        .unwrap_or_default();
    let advertised = |value: &str| options.iter().any(|option| option == value);
    let preferred = model
        .live_fields
        .codex_reasoning
        .as_ref()
        .and_then(|caps| caps.multi_agent_reasoning_effort.as_deref());
    preferred
        .filter(|value| advertised(value))
        .and_then(ReasoningEffort::from_str_opt)
        .or_else(|| advertised("max").then_some(ReasoningEffort::Max))
        .or_else(|| {
            options
                .iter()
                .rev()
                .find_map(|value| ReasoningEffort::from_str_opt(value))
        })
        .ok_or_else(|| "Codex Ultra has no supported fixed reasoning effort".into())
}

pub(super) fn approved_replay(
    mode: CodexMode,
    active: &[ChatMessage],
    now: DateTime<Utc>,
) -> Result<Option<ChatMessage>, String> {
    if mode != CodexMode::Standard {
        let notice = active
            .iter()
            .rev()
            .find_map(TurnNotice::read)
            .filter(|notice| notice.mode == mode)
            .ok_or("Codex mode changed while the request was awaiting approval")?;
        if notice.deadline.is_some_and(|deadline| deadline <= now) {
            return Err("Persistent mode deadline expired. Send a new message to continue.".into());
        }
    }
    // The approval is bound to the exact request, including the previously admitted clock.
    Ok(None)
}

pub(super) fn next_notice(
    mode: CodexMode,
    history: &[ChatMessage],
    active: &[ChatMessage],
    run: u64,
    now: DateTime<Utc>,
    budget: Option<&CodexTurnBudget>,
) -> Result<Option<ChatMessage>, String> {
    let visible = active.iter().rev().find_map(TurnNotice::read);
    if mode == CodexMode::Standard && visible.is_none_or(|notice| notice.mode == mode) {
        return Ok(None);
    }
    let last = history.iter().rposition(TurnNotice::is_marker);
    let previous = last.and_then(|index| {
        let notice = TurnNotice::read(&history[index])?;
        if notice.mode != mode {
            return None;
        }
        // Tool approval and IDE results may re-enter generation with a new run serial.
        if notice.run != run {
            let tail = &history[index + 1..];
            let boundary = tail
                .iter()
                .rev()
                .find(|m| matches!(m.role.as_str(), "assistant" | "user"));
            if boundary.is_some_and(|message| {
                message.role == "user" || message.tool_calls.as_ref().is_none_or(Vec::is_empty)
            }) {
                return None;
            }
        }
        Some(notice)
    });
    let run = previous.map_or(run, |notice| notice.run);
    let announce = previous.is_none()
        || visible != previous
        || !active
            .iter()
            .rev()
            .filter_map(TurnNotice::read)
            .take_while(|notice| notice.mode == mode && notice.run == run)
            .any(|notice| notice.announce);
    if mode == CodexMode::Ultra && !announce {
        return Ok(None);
    }
    let mut notice = TurnNotice {
        mode,
        run,
        now,
        announce,
        deadline: None,
        refresh_at: None,
    };
    if mode == CodexMode::Persistent {
        if let Some(old) = previous {
            if old.deadline.is_some_and(|deadline| now >= deadline) {
                return Err(
                    "Persistent mode deadline expired. Send a new message to continue.".into(),
                );
            }
            if old.refresh_at.is_none_or(|refresh| now < refresh) {
                notice.deadline = old.deadline;
                notice.refresh_at = old.refresh_at;
            }
        }
        if notice.deadline.is_none() {
            let default_budget = CodexTurnBudget {
                budget_seconds: 86_400,
                refresh_interval_seconds: Some(43_200),
            };
            let budget = budget.unwrap_or(&default_budget);
            let seconds = budget.budget_seconds.min(86_400);
            if seconds == 0 {
                return Err("Codex reported an empty Persistent mode budget".into());
            }
            notice.deadline = Some(now + TimeDelta::seconds(seconds.into()));
            notice.refresh_at = budget
                .refresh_interval_seconds
                .filter(|&interval| interval > 0 && interval < seconds)
                .map(|interval| now + TimeDelta::seconds(interval.into()));
        }
    }
    Ok(Some(notice.message()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use refact_core::active_context::{active_context, make_reconstruction_report};
    use refact_core::provider_types::{CodexReasoning, LiveModelFields};
    use serde_json::json;

    fn model() -> ChatModelRecord {
        let efforts = Some(vec![
            "medium".into(),
            "high".into(),
            "xhigh".into(),
            "max".into(),
            "ultra".into(),
            "persistent".into(),
        ]);
        ChatModelRecord {
            base: crate::caps::BaseModelRecord {
                id: "openai_codex/gpt-6.3-astra".into(),
                name: "gpt-6.3-astra".into(),
                wire_format: WireFormat::OpenaiResponses,
                endpoint: CODEX_ENDPOINT.into(),
                enabled: true,
                n_ctx: 65_536,
                ..Default::default()
            },
            reasoning_effort_options: efforts.clone(),
            supports_tools: true,
            live_fields: LiveModelFields {
                reasoning_effort_options: efforts,
                codex_reasoning: Some(CodexReasoning {
                    multi_agent_reasoning_effort: Some("xhigh".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn codex_modes_require_explicit_root_selection_on_the_advertising_route() {
        for level in ["persistent", "ultra"] {
            let mut model = model();
            let mut thread = ThreadParams {
                model: model.base.id.clone(),
                ..Default::default()
            };
            assert_eq!(selected(&thread), None);
            crate::chat::queue::apply_setparams_patch(
                &mut thread,
                &json!({"reasoning_effort":level}),
            );
            assert!(validate(&thread, &model).is_ok());
            thread.parent_id = Some("parent".into());
            assert!(validate(&thread, &model).is_err());
            thread.parent_id = None;
            model.base.id = "secondary/astra".into();
            assert!(validate(&thread, &model).is_err());
            model.base.extra_headers.insert(
                crate::caps::caps::MODEL_BASE_PROVIDER_HEADER.into(),
                "openai_codex".into(),
            );
            assert!(validate(&thread, &model).is_ok());
            model.base.endpoint = "https://api.openai.com/v1/responses".into();
            assert!(validate(&thread, &model).is_err());
            model.base.endpoint = CODEX_ENDPOINT.into();
            model
                .reasoning_effort_options
                .as_mut()
                .unwrap()
                .retain(|v| v != level);
            assert!(validate(&thread, &model).is_err());
            crate::chat::queue::apply_setparams_patch(&mut thread, &json!({"model":"other/model"}));
            assert_eq!(thread.reasoning_effort, None);
        }
    }

    #[test]
    fn ultra_selects_the_advertised_delegation_effort_not_another_mode() {
        let mut model = model();
        assert_eq!(ultra_effort(&model).unwrap(), ReasoningEffort::XHigh);
        for value in ["low", "persistent", "ultra", "unknown"] {
            model
                .live_fields
                .codex_reasoning
                .as_mut()
                .unwrap()
                .multi_agent_reasoning_effort = Some(value.into());
            assert_eq!(ultra_effort(&model).unwrap(), ReasoningEffort::Max);
        }
        model
            .reasoning_effort_options
            .as_mut()
            .unwrap()
            .retain(|v| v != "max");
        assert_eq!(ultra_effort(&model).unwrap(), ReasoningEffort::XHigh);
        model.reasoning_effort_options = Some(vec!["ultra".into(), "persistent".into()]);
        assert!(ultra_effort(&model).is_err());
    }

    #[test]
    fn persistent_replays_one_deadline_after_rebuild_and_refreshes_only_when_due() {
        let start = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let first = next_notice(CodexMode::Persistent, &[], &[], 7, start, None)
            .unwrap()
            .unwrap();
        let restored: ChatMessage =
            serde_json::from_value(serde_json::to_value(first).unwrap()).unwrap();
        let mut history = vec![restored];
        let initial = TurnNotice::read(&history[0]).unwrap();
        assert!(initial.announce);
        assert_eq!(initial.deadline, Some(start + TimeDelta::hours(24)));
        let follow = next_notice(
            CodexMode::Persistent,
            &history,
            &history,
            7,
            start + TimeDelta::seconds(60),
            None,
        )
        .unwrap()
        .unwrap();
        assert!(!TurnNotice::read(&follow).unwrap().announce);
        history.push(follow);
        let mut summary = ChatMessage::new("user".into(), "continue migration".into());
        summary.message_id = "tail".into();
        history.push(make_reconstruction_report(vec![summary], Default::default()).unwrap());
        let active = active_context(&history).unwrap().messages;
        let next = |run, elapsed| {
            next_notice(
                CodexMode::Persistent,
                &history,
                &active,
                run,
                start + TimeDelta::seconds(elapsed),
                None,
            )
        };
        let before = TurnNotice::read(&next(7, 43_199).unwrap().unwrap()).unwrap();
        assert!(before.announce);
        assert_eq!(before.deadline, initial.deadline);
        let due = TurnNotice::read(&next(7, 43_200).unwrap().unwrap()).unwrap();
        assert_eq!(due.deadline, Some(start + TimeDelta::hours(36)));
        assert_eq!(due.refresh_at, initial.deadline);
        assert!(next(7, 86_400).unwrap_err().contains("expired"));
        assert!(next(8, 86_400).unwrap_err().contains("expired"));
    }

    #[test]
    fn approval_replay_is_exact_and_tool_resume_keeps_the_original_clock() {
        let mode = CodexMode::Persistent;
        let start = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let later = start + TimeDelta::minutes(45);
        let first = next_notice(mode, &[], &[], 10, start, None)
            .unwrap()
            .unwrap();
        let mut history = vec![first];
        assert!(approved_replay(mode, &history, later).unwrap().is_none());
        assert!(approved_replay(mode, &history, start + TimeDelta::days(1)).is_err());
        assert!(approved_replay(CodexMode::Ultra, &history, later).is_err());
        let mut call = ChatMessage::new("assistant".into(), String::new());
        call.tool_calls = Some(
            serde_json::from_value(json!([{
                "id":"call_1", "type":"function", "function":{"name":"python", "arguments":"{}"}
            }]))
            .unwrap(),
        );
        history.push(call);
        let mut tool = ChatMessage::new("tool".into(), "approved and done".into());
        tool.tool_call_id = "call_1".into();
        history.push(tool);
        let history_json = serde_json::to_string(&history).unwrap();
        let mut history: Vec<ChatMessage> = serde_json::from_str(&history_json).unwrap();
        let cutoff = start + TimeDelta::days(1);
        assert!(next_notice(mode, &history, &history, 11, cutoff, None)
            .unwrap_err()
            .contains("expired"));
        let resumed = next_notice(mode, &history, &history, 11, later, None)
            .unwrap()
            .unwrap();
        let marker = TurnNotice::read(&resumed).unwrap();
        assert_eq!(marker.deadline, Some(start + TimeDelta::days(1)));
        assert!(!marker.announce);
        history.push(resumed);
        history.push(ChatMessage::new("user".into(), "next request".into()));
        let fresh = next_notice(mode, &history, &history, 12, cutoff, None)
            .unwrap()
            .unwrap();
        assert_eq!(
            TurnNotice::read(&fresh).unwrap().deadline,
            Some(cutoff + TimeDelta::days(1))
        );
    }

    #[tokio::test]
    async fn codex_modes_reach_wire_and_preserve_the_sent_prefix_across_tool_calls() {
        use crate::app_state::AppState;
        use crate::at_commands::at_commands::AtCommandsContext;
        use crate::call_validation::ChatMeta;
        use crate::chat::cache_diagnostics::prepare_sent_history;
        use crate::chat::prepare::{
            prepare_chat_passthrough_with_model, ChatPrepareOptions, PrepareOutcome,
        };
        use crate::scratchpad_abstract::HasTokenizerAndEot;
        use refact_llm::adapter::{get_adapter, AdapterSettings};
        use std::sync::Arc;
        use tokio::sync::Mutex;

        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let model = model();
        let id = &model.base.id;
        let wire = model.base.wire_format;
        let settings = AdapterSettings {
            api_key: String::new(),
            auth_token: String::new(),
            endpoint: CODEX_ENDPOINT.into(),
            extra_headers: Default::default(),
            model_name: model.base.name.clone(),
            supports_tools: true,
            supports_reasoning: true,
            reasoning_type: None,
            supports_temperature: false,
            supports_max_completion_tokens: false,
            eof_is_done: false,
            native_web_search_enabled: false,
            supports_cache_control: false,
        };
        let meta = ChatMeta {
            chat_id: "codex-root".into(),
            ..Default::default()
        };
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let mut messages = vec![ChatMessage::new("user".into(), "check progress".into())];
        let mut checkpoint = None;
        for (idx, (level, wire_effort, run)) in [
            ("max", "max", 1),
            ("persistent", "disabled", 2),
            ("persistent", "disabled", 2),
            ("ultra", "xhigh", 3),
            ("high", "high", 4),
        ]
        .into_iter()
        .enumerate()
        {
            let thread = ThreadParams {
                id: meta.chat_id.clone(),
                model: id.clone(),
                reasoning_effort: Some(level.into()),
                boost_reasoning: Some(true),
                ..Default::default()
            };
            let mode = selected(&thread).unwrap_or(CodexMode::Standard);
            if idx == 2 {
                let mut assistant = ChatMessage::new("assistant".into(), String::new());
                assistant.tool_calls = Some(serde_json::from_value(json!([{
                    "id":"call_1", "type":"function", "function":{"name":"wait", "arguments":"{}"}
                }])).unwrap());
                messages.push(assistant);
                let mut result = ChatMessage::new("tool".into(), "completed".into());
                result.tool_call_id = "call_1".into();
                messages.push(result);
            } else if idx > 0 {
                messages.push(ChatMessage::new("assistant".into(), "done".into()));
                messages.push(ChatMessage::new("user".into(), "next".into()));
            }
            let notice = next_notice(
                mode,
                &messages,
                &messages,
                run,
                now + TimeDelta::minutes(idx as i64),
                None,
            )
            .unwrap();
            let ccx = AtCommandsContext::new_from_app(
                app.clone(),
                65_536,
                1,
                false,
                messages.clone(),
                meta.chat_id.clone(),
                None,
                id.clone(),
                None,
                None,
            )
            .await;
            let mut sampling = crate::chat::prepare::sampling_parameters_for_thread(
                &Default::default(),
                &Default::default(),
                &thread,
                id,
            );
            let options = ChatPrepareOptions {
                prepend_system_prompt: false,
                allow_at_commands: false,
                allow_tool_prerun: false,
                append_only_history: true,
                codex_mode: Some(mode),
                codex_notice: notice,
                ..Default::default()
            };
            let PrepareOutcome::Ready(prepared) = prepare_chat_passthrough_with_model(
                gcx.clone(),
                Arc::new(Mutex::new(ccx)),
                &HasTokenizerAndEot::new(None),
                messages.clone(),
                &thread,
                id,
                &model,
                "agent",
                vec![],
                &meta,
                &mut sampling,
                &options,
            )
            .await
            .unwrap() else {
                panic!("unexpected pending request")
            };
            messages.extend(options.codex_notice);
            let body = get_adapter(wire)
                .build_http(&prepared.llm_request, &settings)
                .unwrap()
                .body;
            assert_eq!(body["reasoning"]["effort"], wire_effort, "{level}");
            assert_eq!(body["store"], false);
            assert!(body["reasoning"].get("experimental").is_none());
            let input = body["input"].as_array().unwrap();
            let tail = input.last().unwrap();
            if idx == 0 {
                assert_eq!(input.len(), 1);
            } else {
                assert_eq!(tail["role"], "developer");
                let text = tail["content"][0]["text"].as_str().unwrap();
                match idx {
                    1 => assert!(
                        text.contains("<persistent_mode>")
                            && text.contains("<current_time_reminder>")
                    ),
                    2 => {
                        assert!(!text.contains("<persistent_mode>"));
                        assert!(text.contains("<current_time_reminder>"));
                        assert_eq!(input[input.len() - 2]["type"], "function_call_output");
                        assert_eq!(input[input.len() - 2]["call_id"], "call_1");
                    }
                    3 => {
                        assert!(text.contains("Proactively delegate") && !text.contains("deadline"))
                    }
                    4 => assert!(text.contains("modes are off")),
                    _ => unreachable!(),
                }
            }
            let sent =
                prepare_sent_history(id.clone(), &body, wire, false, checkpoint.as_ref(), || {
                    Ok(())
                })
                .unwrap();
            checkpoint = Some(sent.checkpoint(checkpoint.as_ref()).unwrap().clone());
        }
    }

    #[test]
    fn fixed_budget_and_mode_transitions_do_not_renew_or_leak() {
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let budget = CodexTurnBudget {
            budget_seconds: 3600,
            refresh_interval_seconds: None,
        };
        let first = next_notice(CodexMode::Persistent, &[], &[], 1, now, Some(&budget))
            .unwrap()
            .unwrap();
        let history = vec![first];
        let notice = TurnNotice::read(&history[0]).unwrap();
        assert_eq!(notice.refresh_at, None);
        assert_eq!(notice.deadline, Some(now + TimeDelta::hours(1)));
        let ultra = next_notice(CodexMode::Ultra, &history, &history, 2, now, None)
            .unwrap()
            .unwrap();
        assert!(TurnNotice::read(&ultra).unwrap().deadline.is_none());
        let history = vec![ultra];
        assert!(
            next_notice(CodexMode::Ultra, &history, &history, 2, now, None)
                .unwrap()
                .is_none()
        );
        let off = next_notice(CodexMode::Standard, &history, &history, 3, now, None)
            .unwrap()
            .unwrap();
        let history = vec![off];
        assert!(
            next_notice(CodexMode::Standard, &history, &history, 4, now, None)
                .unwrap()
                .is_none()
        );
    }
}
