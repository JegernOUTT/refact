use std::sync::Mutex;

use super::super::bounded::{run, run_paused};
use super::*;
use crate::backend::{Closed, Method};
use crate::testing::{reply, FakeBackend, PROJECT};

const CHAT: &str = "c6aeb26c-01c6-4914-af40-a6d09dc41b04";
const COMMANDS: &str = "/chats/*/commands";
const REVISION: &str = "123456789abc4def8abc123456789abc.0000000000000001";
const NEWER: &str = "123456789abc4def8abc123456789abc.0000000000000002";

type Answer = Result<EngineReply, BackendError>;

fn model(id: &str, name: &str, enabled: bool, more: Value) -> (String, Value) {
    let mut model = json!({
        "type": "chat", "id": id, "name": id.split('/').next_back(), "display_name": name,
        "n_ctx": 200_000, "enabled": enabled, "supports_tools": true, "supports_agent": true,
        "reasoning_effort_options": null, "supports_thinking_budget": false,
        "supports_adaptive_thinking_budget": false, "max_thinking_tokens": null,
    });
    model
        .as_object_mut()
        .unwrap()
        .extend(more.as_object().unwrap().clone());
    (id.to_owned(), model)
}

fn caps() -> Value {
    let models: Map<String, Value> = [
        model(
            "claude_code/opus",
            "Claude Opus",
            true,
            json!({"reasoning_effort_options": ["low", "medium", "high", "xhigh"], "supports_thinking_budget": true}),
        ),
        model("claude_code/old", "Claude Old", false, json!({})),
        model("groq/qwen", "Qwen", true, json!({"supports_thinking_budget": true})),
        model("openai/mini", "Mini", true, json!({"display_name": null, "n_ctx": 0})),
    ]
    .into_iter()
    .collect();
    json!({
        "caps_version": 3, "chat_models": models, "chat_default_model": "claude_code/opus",
        "chat_model_2": "", "task_planner_agent_model": "", "chat_thinking_model": "",
        "chat_light_model": "openai/mini", "chat_buddy_model": "", "chat_memory_model": "",
        "metadata": {"features": []},
    })
}

fn modes() -> Value {
    let mode = |id: &str, title: &str, description: &str, edits: bool, commands: bool| {
        json!({
            "id": id, "title": title, "description": description, "tools_count": 12,
            "thread_defaults": {
                "include_project_info": true,
                "auto_approve_editing_tools": edits,
                "auto_approve_dangerous_commands": commands,
            },
            "ui": {"order": 1, "tags": []},
        })
    };
    json!({"modes": [
        mode("agent", "Agent", "Does the work.", false, false),
        mode("review", "Review", "", true, false),
    ]})
}

fn commands() -> Value {
    json!({
        "commands": [
            {"name": "ship", "description": "Review and land", "argument_hint": "[branch]", "source": "project_refact"},
            {"name": "pdf", "description": "The command", "source": "global_refact"},
        ],
        "skills": [
            {"name": "docs", "description": "Write docs", "user_invocable": true, "source": "global_claude"},
            {"name": "pdf", "description": "The skill", "user_invocable": true, "source": "global_claude"},
            {"name": "internal", "description": "Hidden", "user_invocable": false, "source": "builtin_refact"},
        ],
    })
}

fn sections(name: &str, value: Value) -> Frame {
    Frame::Snapshot(json!({"schema_version": 1, "sections": {name: value}}))
}

fn change(name: &str, value: Value) -> Frame {
    Frame::Delta(json!({"schema_version": 1, "section": name, "value": value}))
}

async fn connected() -> (Arc<FakeBackend>, Arc<Catalog>) {
    let backend = FakeBackend::new("/work/demo");
    backend.publish(Topic::project(CAPS_TOPIC), sections("caps", caps()));
    backend.publish(Topic::project(MODES_TOPIC), sections("modes", modes()));
    backend.publish(Topic::project(COMMANDS_TOPIC), Frame::Snapshot(commands()));
    let catalog = Catalog::connect(Engine::new(backend.clone(), PROJECT))
        .await
        .unwrap();
    (backend, catalog)
}

fn thread(more: Value) -> Map<String, Value> {
    let mut thread = json!({
        "id": CHAT, "title": "Fix it", "model": "claude_code/opus", "mode": "agent", "tool_use": "agent",
        "auto_approve_editing_tools": false, "auto_approve_dangerous_commands": false,
        "autonomous_no_confirm": false, "include_project_info": true,
    });
    let thread = thread.as_object_mut().unwrap();
    thread.extend(more.as_object().unwrap().clone());
    thread.clone()
}

fn view(more: Value) -> ChatView {
    ChatView {
        current: true,
        thread: thread(more),
        settings_revision: Some(REVISION.into()),
        ..ChatView::default()
    }
}

fn settings_state(more: Value, revision: &str) -> Frame {
    Frame::Snapshot(json!({
        "type": "snapshot", "chat_id": CHAT, "seq": "7", "thread": thread(more), "settings_revision": revision,
    }))
}

/// Answers the chat's commands one after the other.
fn answer_commands(backend: &FakeBackend, answers: Vec<Answer>) {
    let answers = Mutex::new(answers.into_iter());
    backend.route(Method::Post, COMMANDS, move |_| {
        answers
            .lock()
            .unwrap()
            .next()
            .expect("an unexpected command")
    });
}

fn sent(backend: &FakeBackend) -> Vec<Value> {
    backend
        .calls_to(Method::Post, COMMANDS)
        .into_iter()
        .map(|call| call.body.unwrap())
        .collect()
}

fn applied() -> Answer {
    reply(
        200,
        json!({"status": "applied", "settings": {"status": "applied", "current_revision": NEWER}}),
    )
}

fn conflict(reason: &str) -> Answer {
    reply(
        409,
        json!({
            "code": "settings_conflict", "reason": reason, "current_revision": NEWER, "phase": "mutation",
            "error": "Chat settings changed. Refresh the settings before sending again.",
        }),
    )
}

fn lost() -> Answer {
    Err(BackendError::OutcomeUnknown("the reply was lost".into()))
}

fn choice(value: &str) -> ConfigValue {
    ConfigValue::Choice(value.into())
}

fn select(options: &[ConfigOption], id: &str) -> (String, Vec<Choice>) {
    let option = options.iter().find(|option| option.id == id).unwrap();
    let ConfigKind::Select {
        current,
        choices,
        ..
    } = &option.kind
    else {
        panic!("{id} is not a select");
    };
    (current.clone(), choices.clone())
}

fn values(choices: &[Choice]) -> Vec<&str> {
    choices.iter().map(|choice| choice.value.as_str()).collect()
}

#[test]
fn connecting_waits_until_the_engine_has_worked_everything_out() {
    run(async {
        let backend = FakeBackend::new("/work/demo");
        backend.publish(Topic::project(CAPS_TOPIC), sections("caps", Value::Null));
        backend.publish(Topic::project(MODES_TOPIC), sections("modes", modes()));
        backend.publish(Topic::project(COMMANDS_TOPIC), Frame::Snapshot(commands()));
        let mut connecting = tokio::spawn(Catalog::connect(Engine::new(backend.clone(), PROJECT)));
        backend
            .wait_for_subscriber(&Topic::project(COMMANDS_TOPIC))
            .await;
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert!(!connecting.is_finished());

        backend.publish(Topic::project(CAPS_TOPIC), change("caps", caps()));
        let catalog = (&mut connecting).await.unwrap().unwrap();
        assert!(catalog.has_usable_model());
        assert_eq!(catalog.context_window("claude_code/opus"), Some(200_000));
        assert_eq!(catalog.context_window("openai/mini"), None);
        assert_eq!(catalog.context_window("gone/model"), None);
    });
}

#[test]
fn connecting_fails_when_the_catalog_never_arrives_or_is_refused() {
    run_paused(async {
        let backend = FakeBackend::new("/work/demo");
        let engine = Engine::new(backend.clone(), PROJECT);
        let error = Catalog::connect(engine.clone()).await.err().unwrap();
        assert!(matches!(error, BackendError::Unavailable(_)), "{error:?}");

        let connecting = tokio::spawn(Catalog::connect(engine));
        backend
            .wait_for_subscriber(&Topic::project(COMMANDS_TOPIC))
            .await;
        backend.publish(
            Topic::project(MODES_TOPIC),
            Frame::Closed(Closed::Ended("the daemon is gone".into())),
        );
        assert_eq!(
            connecting.await.unwrap().err(),
            Some(BackendError::Unavailable("the daemon is gone".into()))
        );
    });
}

#[test]
fn a_mode_says_what_it_does_without_asking_in_a_sentence_of_its_own() {
    let edits = json!({"auto_approve_editing_tools": true});
    let described = |description: &str, defaults: &Value| {
        let mode = json!({"id": "agent", "description": description, "thread_defaults": defaults});
        mode_description(&serde_json::from_value(mode).unwrap())
    };
    for (description, expected) in [
        (
            "Works in steps",
            "Works in steps. Edits files without asking.",
        ),
        (
            "Works in steps. ",
            "Works in steps. Edits files without asking.",
        ),
        ("Ready?", "Ready? Edits files without asking."),
        ("", "Edits files without asking."),
    ] {
        assert_eq!(described(description, &edits).as_deref(), Some(expected));
    }
    let asks = json!({});
    assert_eq!(
        described("Works in steps", &asks).as_deref(),
        Some("Works in steps")
    );
    assert_eq!(described(" ", &asks), None);
}

#[test]
fn options_offer_what_is_enabled_in_a_fixed_order() {
    run(async {
        let (_backend, catalog) = connected().await;
        let options = catalog.options(&view(json!({})), &Features::default());
        let shape: Vec<_> = options
            .iter()
            .map(|option| (option.id.as_str(), option.category))
            .collect();
        assert_eq!(
            shape,
            [
                ("mode", ConfigCategory::Mode),
                ("model", ConfigCategory::Model),
                ("thought_level", ConfigCategory::ThoughtLevel),
                ("approvals", ConfigCategory::Other),
            ]
        );

        let (current, modes) = select(&options, "mode");
        assert_eq!(current, "agent");
        assert_eq!(values(&modes), ["agent", "review"]);
        assert_eq!(modes[0].description.as_deref(), Some("Does the work."));
        assert_eq!(
            modes[1].description.as_deref(),
            Some("Edits files without asking.")
        );

        let (current, models) = select(&options, "model");
        assert_eq!(current, "claude_code/opus");
        let rows: Vec<_> = models
            .iter()
            .map(|model| {
                (
                    model.value.as_str(),
                    model.name.as_str(),
                    model.group.as_deref(),
                    model.efforts.len(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("claude_code/opus", "Claude Opus", Some("Claude Code"), 4),
                ("groq/qwen", "Qwen", Some("Groq"), 0),
                ("openai/mini", "mini", Some("OpenAI"), 0),
            ]
        );
        assert!(matches!(
            &options[1].kind,
            ConfigKind::Select { recommended: Some(id), .. } if id == "claude_code/opus"
        ));

        let (current, efforts) = select(&options, "thought_level");
        assert_eq!(current, "default");
        assert_eq!(
            values(&efforts),
            ["default", "low", "medium", "high", "xhigh"]
        );

        let without = catalog.options(&view(json!({"model": "openai/mini"})), &Features::default());
        assert!(without.iter().all(|option| option.id != "thought_level"));
    });
}

#[test]
fn options_show_the_current_value_even_when_it_is_no_longer_offered() {
    run(async {
        let (_backend, catalog) = connected().await;
        for (settings, option, current, name) in [
            (
                json!({"model": "claude_code/old"}),
                "model",
                "claude_code/old",
                "Claude Old",
            ),
            (
                json!({"model": "gone/model"}),
                "model",
                "gone/model",
                "gone/model",
            ),
            (json!({"mode": "my-mode"}), "mode", "my-mode", "my-mode"),
            (json!({"model": ""}), "model", "", "Not set"),
            (
                json!({"reasoning_effort": "max"}),
                "thought_level",
                "max",
                "Max",
            ),
            (
                json!({"reasoning_effort": "xhigh"}),
                "thought_level",
                "xhigh",
                "Extra high",
            ),
            (
                json!({"boost_reasoning": true}),
                "thought_level",
                "medium",
                "Medium",
            ),
            (
                json!({"boost_reasoning": false}),
                "thought_level",
                "off",
                "Off",
            ),
            (
                json!({"thinking_budget": 16384, "reasoning_effort": "low"}),
                "thought_level",
                "budget",
                "16384 thinking tokens",
            ),
            (
                json!({"model": "groq/qwen", "boost_reasoning": true}),
                "thought_level",
                "on",
                "On",
            ),
            (
                json!({"model": "groq/qwen", "reasoning_effort": "high"}),
                "thought_level",
                "default",
                "Default",
            ),
        ] {
            let options = catalog.options(&view(settings.clone()), &Features::default());
            let (shown, choices) = select(&options, option);
            assert_eq!(shown, current, "{settings}");
            let matching: Vec<_> = choices
                .iter()
                .filter(|choice| choice.value == current)
                .map(|choice| choice.name.as_str())
                .collect();
            assert_eq!(matching, [name], "{settings}");
        }
    });
}

#[test]
fn approvals_never_show_less_freedom_than_the_agent_has() {
    run(async {
        let (_backend, catalog) = connected().await;
        for (edits, commands, autonomous, expected) in [
            (false, false, false, "ask"),
            (true, false, false, "edits"),
            (false, true, false, "all"),
            (true, true, false, "all"),
            (false, false, true, "all"),
            (true, false, true, "all"),
        ] {
            let view = view(json!({
                "auto_approve_editing_tools": edits,
                "auto_approve_dangerous_commands": commands,
                "autonomous_no_confirm": autonomous,
            }));
            let (current, choices) =
                select(&catalog.options(&view, &Features::default()), "approvals");
            assert_eq!(current, expected);
            assert_eq!(values(&choices), ["ask", "edits", "all"]);
        }
    });
}

#[test]
fn the_catalog_follows_changes_and_keeps_what_it_knows() {
    run(async {
        let (backend, catalog) = connected().await;
        let mut version = catalog.watch();
        let caps_topic = Topic::project(CAPS_TOPIC);
        // While the engine reloads, it reports nothing at all, then the same again.
        backend.publish(caps_topic.clone(), change("caps", Value::Null));
        backend.publish(caps_topic.clone(), Frame::Stale("reconnecting".into()));
        backend.publish(caps_topic.clone(), sections("caps", caps()));
        let mut fewer = caps();
        for model in fewer["chat_models"].as_object_mut().unwrap().values_mut() {
            model["enabled"] = json!(false);
        }
        backend.publish(caps_topic, change("caps", fewer));
        version.changed().await.unwrap();
        assert_eq!(*version.borrow_and_update(), 1);
        assert!(!catalog.has_usable_model());

        backend.publish(
            Topic::project(COMMANDS_TOPIC),
            Frame::Snapshot(json!({"commands": [], "skills": []})),
        );
        version.changed().await.unwrap();
        let names = catalog.commands().into_iter().map(|command| command.name);
        assert_eq!(names.collect::<Vec<_>>(), [COMPACT]);
    });
}

#[test]
fn commands_are_those_a_user_can_type() {
    run(async {
        let (_backend, catalog) = connected().await;
        let command = |name: &str, description: &str, hint: Option<&str>, skill: bool| Command {
            name: name.into(),
            description: description.into(),
            hint: hint.map(str::to_owned),
            skill: skill.then(|| Skill {
                name: name.into(),
                path: None,
            }),
        };
        assert_eq!(
            catalog.commands(),
            [
                command("ship", "Review and land", Some("[branch]"), false),
                command("pdf", "The command", None, false),
                command("docs", "Write docs", None, true),
                command(
                    COMPACT,
                    "Summarize the conversation to free up context",
                    None,
                    false
                ),
            ]
        );
    });
}

#[test]
fn a_choice_becomes_one_versioned_change() {
    run(async {
        let (backend, catalog) = connected().await;
        for (model, option, value, patch) in [
            (
                "claude_code/opus",
                "model",
                "groq/qwen",
                json!({"model": "groq/qwen"}),
            ),
            (
                "claude_code/opus",
                "mode",
                "review",
                json!({"mode": "review"}),
            ),
            (
                "claude_code/opus",
                "thought_level",
                "high",
                json!({"reasoning_effort": "high", "thinking_budget": null, "temperature": null}),
            ),
            (
                "claude_code/opus",
                "thought_level",
                "default",
                json!({"reasoning_effort": null, "boost_reasoning": null, "thinking_budget": null}),
            ),
            (
                "groq/qwen",
                "thought_level",
                "off",
                json!({"boost_reasoning": false, "thinking_budget": null}),
            ),
        ] {
            answer_commands(&backend, vec![applied()]);
            let view = view(json!({"model": model}));
            catalog
                .set(CHAT, &view, option, &choice(value))
                .await
                .unwrap();
            let command = sent(&backend).pop().unwrap();
            assert_eq!(command["type"], "set_params_versioned");
            assert_eq!(command["mutation"]["expected_revision"], REVISION);
            assert_eq!(command["mutation"]["patch"], patch);
        }
        assert_eq!(sent(&backend).len(), 5);
    });
}

#[test]
fn a_choice_that_is_not_offered_is_not_sent() {
    run(async {
        let (backend, catalog) = connected().await;
        for (model, option, value) in [
            ("claude_code/opus", "model", choice("claude_code/old")),
            ("claude_code/opus", "thought_level", choice("max")),
            ("openai/mini", "thought_level", choice("low")),
            ("claude_code/opus", "approvals", choice("everything")),
            ("claude_code/opus", "colour", choice("red")),
            ("claude_code/opus", "mode", ConfigValue::Toggle(true)),
        ] {
            let view = view(json!({"model": model}));
            let error = catalog.set(CHAT, &view, option, &value).await.unwrap_err();
            assert!(
                matches!(error, SettingError::Invalid(_)),
                "{option}: {error:?}"
            );
        }
        // Confirming an outdated value that the chat still has changes nothing.
        catalog
            .set(
                CHAT,
                &view(json!({"model": "gone/model"})),
                "model",
                &choice("gone/model"),
            )
            .await
            .unwrap();
        assert!(backend.calls().is_empty());
    });
}

#[test]
fn an_outdated_change_is_made_once_more_on_the_current_settings() {
    run(async {
        for reason in ["stale_revision", "wrong_incarnation"] {
            let (backend, catalog) = connected().await;
            backend.publish(
                Topic::chat("chat.settings", CHAT),
                settings_state(json!({"mode": "review"}), NEWER),
            );
            answer_commands(&backend, vec![conflict(reason), applied()]);
            catalog
                .set(CHAT, &view(json!({})), "model", &choice("groq/qwen"))
                .await
                .unwrap();
            let sent = sent(&backend);
            let [first, second] = &sent[..] else {
                panic!("{sent:?}");
            };
            assert_eq!(second["mutation"]["expected_revision"], NEWER);
            assert_eq!(second["mutation"]["patch"], json!({"model": "groq/qwen"}));
            assert_ne!(
                first["mutation"]["mutation_id"],
                second["mutation"]["mutation_id"]
            );
        }
    });
}

#[test]
fn a_second_conflict_is_reported() {
    run(async {
        let (backend, catalog) = connected().await;
        backend.publish(
            Topic::chat("chat.settings", CHAT),
            settings_state(json!({}), NEWER),
        );
        answer_commands(
            &backend,
            vec![conflict("stale_revision"), conflict("stale_revision")],
        );
        let error = catalog
            .set(CHAT, &view(json!({})), "model", &choice("groq/qwen"))
            .await
            .unwrap_err();
        assert!(matches!(error, SettingError::Refused(_)), "{error:?}");
        assert_eq!(sent(&backend).len(), 2);
    });
}

#[test]
fn an_effort_chosen_for_another_model_is_not_applied_to_the_new_one() {
    run(async {
        let (backend, catalog) = connected().await;
        backend.publish(
            Topic::chat("chat.settings", CHAT),
            settings_state(json!({"model": "openai/mini"}), NEWER),
        );
        answer_commands(&backend, vec![conflict("stale_revision")]);
        let error = catalog
            .set(CHAT, &view(json!({})), "thought_level", &choice("high"))
            .await
            .unwrap_err();
        assert!(matches!(error, SettingError::Invalid(_)), "{error:?}");
    });
}

#[test]
fn a_lost_reply_repeats_the_identical_mutation_once() {
    run(async {
        let (backend, catalog) = connected().await;
        answer_commands(
            &backend,
            vec![lost(), reply(200, json!({"status": "replayed"}))],
        );
        catalog
            .set(CHAT, &view(json!({})), "mode", &choice("review"))
            .await
            .unwrap();
        let repeated = sent(&backend);
        assert_eq!(repeated.len(), 2);
        assert_eq!(repeated[0], repeated[1]);

        // Not reaching the engine the second time says nothing about the first.
        let (backend, catalog) = connected().await;
        answer_commands(
            &backend,
            vec![lost(), Err(BackendError::NotSent("no connection".into()))],
        );
        let error = catalog
            .set(CHAT, &view(json!({})), "mode", &choice("review"))
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                SettingError::Backend(BackendError::OutcomeUnknown(_))
            ),
            "{error:?}"
        );
        assert_eq!(sent(&backend).len(), 2);
    });
}

#[test]
fn other_conflicts_are_explained() {
    run(async {
        let (backend, catalog) = connected().await;
        answer_commands(
            &backend,
            vec![
                conflict("model_unavailable"),
                reply(
                    409,
                    json!({"code": "authority_changed", "error": "The planner took over"}),
                ),
            ],
        );
        let mut errors = Vec::new();
        for _ in 0..2 {
            let result = catalog
                .set(CHAT, &view(json!({})), "model", &choice("groq/qwen"))
                .await;
            errors.push(result.unwrap_err().to_string());
        }
        assert_eq!(
            errors,
            [
                "This model is not available any more.",
                "The planner took over"
            ]
        );
    });
}

#[test]
fn approvals_set_every_flag_that_grants_more() {
    run(async {
        let (backend, catalog) = connected().await;
        let applied = || {
            reply(
                200,
                json!({"status": "applied", "settings_revision": NEWER}),
            )
        };
        answer_commands(&backend, vec![applied(), applied(), applied()]);
        for value in ["ask", "edits", "all"] {
            catalog
                .set(CHAT, &view(json!({})), "approvals", &choice(value))
                .await
                .unwrap();
        }
        let sent = sent(&backend);
        assert!(sent.iter().all(|command| command["type"] == "set_params"));
        let patches: Vec<_> = sent
            .iter()
            .map(|command| command["patch"].clone())
            .collect();
        assert_eq!(
            patches,
            [
                json!({"auto_approve_editing_tools": false, "auto_approve_dangerous_commands": false, "autonomous_no_confirm": false}),
                json!({"auto_approve_editing_tools": true, "auto_approve_dangerous_commands": false, "autonomous_no_confirm": false}),
                json!({"auto_approve_editing_tools": true, "auto_approve_dangerous_commands": true}),
            ]
        );
    });
}

#[test]
fn a_lost_reply_about_approvals_is_settled_by_the_chat() {
    run(async {
        for (made, settings) in [
            (true, json!({"auto_approve_editing_tools": true})),
            (false, json!({})),
        ] {
            let (backend, catalog) = connected().await;
            backend.publish(
                Topic::chat("chat.settings", CHAT),
                settings_state(settings, NEWER),
            );
            answer_commands(&backend, vec![lost()]);
            let result = catalog
                .set(CHAT, &view(json!({})), "approvals", &choice("edits"))
                .await;
            if made {
                assert_eq!(result, Ok(()));
            } else {
                let unknown = BackendError::OutcomeUnknown("the reply was lost".into());
                assert_eq!(result, Err(SettingError::Backend(unknown)));
            }
            assert_eq!(sent(&backend).len(), 1);
        }
    });
}
