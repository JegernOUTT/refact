use std::collections::HashSet;

use crate::call_validation::ChatMessage;
use crate::ext::skills::builtin::{self, BuiltinSkillKind};
use crate::ext::skills_context::{expand_skill_includes, SkillCompanions, SkillsAutoTrigger};
use super::types::ChatSession;

const MARKER: &str = "refact_tool_guide";

// Match recorded operations, never arguments, model-written Python or result text.
fn topic(tool: &str) -> Option<&'static str> {
    Some(match tool {
        "python" | "llm" => "python-code-mode",
        "ask_questions" | "show" => "presentation",
        "get_goal" | "set_goal" | "update_goal" | "validate_goal" => "goals",
        "worktree_create" | "worktree_merge" | "work_inspect" => "worktrees",
        "git" => "git",
        "tree" | "glob" | "grep" | "search_pattern" | "search_symbol_definition" => {
            "code-navigation"
        }
        "codegraph_overview" | "code_health" | "code_duplication" | "dead_code"
        | "security_scan" | "pr_blast" | "code_map" | "git_risk" | "code_why" => "codegraph-review",
        "cat"
        | "read"
        | "replace"
        | "create_textdoc"
        | "apply_patch"
        | "undo_textdoc"
        | "rm"
        | "mv"
        | "add_workspace_folder" => "workspace-files",
        "shell" | "run" | "shell_service" | "tool_job" | "clean_background_processes" => {
            "shell-processes"
        }
        "schedule" => "scheduling",
        "manage_mcp" => "mcp",
        "web" | "web_search" => "web-search",
        "chrome" | "browser" | "feeds" | "ui_probe" | "mark_elements" | "contrast_audit"
        | "image_region" | "visual_diff" | "design_review" | "visual_qa" => "browser-visual-qa",
        "desktop" => "computer-use",
        "knowledge" | "create_knowledge" | "search_trajectories" | "get_trajectory_context" => {
            "knowledge-history"
        }
        "spawn_agent" | "spawn_agents_batch" | "assign_agent" | "ready_cards" | "agent_finish"
        | "check_agents" | "merge_agent" | "agent_steer" | "agent_ask_planner" | "agent_diff"
        | "agent_pulse" | "agent_chat_summary" | "planner_reply" | "restart_agent" => "task-board",
        "subagent" | "agents_overview" | "work_overview" => "agents",
        "app" => "apps",
        "engine.chats.artifacts"
        | "engine.chats.import_artifact"
        | "engine.chats.read_artifact" => "artifacts",
        "engine.modes.skills" | "engine.modes.set_skills_trigger" => "skill-authoring",
        "engine.chat.messages" | "engine.chats.compact_preview" => "context-recovery",
        _ if tool.starts_with("engine.") => match tool.split('.').nth(1)? {
            "models" | "providers" | "integrations" => "integrations-models",
            "recovery" => "context-recovery",
            "scheduler" => "scheduling",
            "knowledge" => "knowledge-history",
            "agents" => "agents",
            _ => "engine-operations",
        },
        _ => match tool.split_once('_')?.0 {
            // Python facades record each typed operation as `<namespace>_<op>`.
            "desktop" => "computer-use",
            "browser" | "feeds" => "browser-visual-qa",
            "mcp" => "mcp",
            "review" => "review",
            "process" => "shell-processes",
            "agent" => "agents",
            "board" | "task" | "card" => "task-board",
            "update" if tool.starts_with("update_textdoc") => "workspace-files",
            "app" => "apps",
            "buddy" => "buddy",
            "skill" => "skill-authoring",
            _ => return None,
        },
    })
}

// A nested record names the operation; availability names the Python binding or namespace
// that issued it. The `browser` facade lowers to `chrome`, so either name proves the surface.
fn binding_available(tool: &str, available: &HashSet<String>) -> bool {
    let names: &[&str] = match tool {
        "mcp_tool_search" => &["mcp_search"],
        "chrome" => &["chrome", "browser"],
        _ if tool.starts_with("engine.") => &["engine"],
        _ => match tool.split_once('_').map(|(namespace, _)| namespace) {
            Some("desktop") => &["desktop"],
            Some("feeds") => &["feeds"],
            Some("browser") => &["browser", "chrome"],
            _ => return available.contains(tool),
        },
    };
    names.iter().any(|name| available.contains(*name))
}

pub(super) struct Guide {
    id: &'static str,
    full: bool,
}

impl Guide {
    pub(super) async fn render(self) -> Result<ChatMessage, String> {
        let id = self.id;
        let content = if self.full {
            let body =
                builtin::load_body(id).ok_or_else(|| format!("Missing built-in guide {id}"))?;
            let (body, _) = expand_skill_includes(body, SkillCompanions::Embedded(id)).await?;
            format!("## Tool guide: {id}\nShipped guidance for recent tool use, not a pinned activation or permission grant. No need to reload it.\n\n{body}")
        } else {
            format!("Related skill: `{id}`. If continuing this workflow, call `activate_skill(name=\"{id}\")` before the next specialized step. Skip incidental use.")
        };
        let mut notice = ChatMessage::new("cd_instruction".into(), content);
        notice.message_id = uuid::Uuid::new_v4().to_string();
        notice.tool_call_id = MARKER.into();
        notice.extra.insert("guide_id".into(), id.into());
        notice.extra.insert("guide_full".into(), self.full.into());
        Ok(notice)
    }
}

pub(super) fn for_results(
    messages: &[ChatMessage],
    session: &ChatSession,
    available: &HashSet<String>,
) -> Option<Guide> {
    let full = match session.tool_guide_mode {
        SkillsAutoTrigger::Off => return None,
        SkillsAutoTrigger::IndexOnly => session.free_skill_slots() == 0,
        SkillsAutoTrigger::InjectFull => true,
    };
    if !available.contains("activate_skill") {
        return None;
    }
    let visible = |m: &ChatMessage| !refact_core::chat_types::is_never_model_visible(m);
    let last = messages
        .iter()
        .rposition(|m| visible(m) && matches!(m.role.as_str(), "assistant" | "user"))?;
    let assistant = &messages[last];
    if assistant.role != "assistant" {
        return None;
    }
    let calls = assistant.tool_calls.as_ref()?;
    let mut topics = Vec::new();
    for result in messages[last + 1..].iter().rev().filter(|m| visible(m)) {
        if result.role == "cd_instruction" && result.tool_call_id == MARKER {
            return None;
        }
        if !matches!(result.role.as_str(), "tool" | "diff") || result.tool_call_id.is_empty() {
            continue;
        }
        let Some(call) = calls.iter().find(|call| call.id == result.tool_call_id) else {
            continue;
        };
        let name = call.function.name.as_str();
        if !available.contains(name) || result.tool_failed == Some(true) {
            continue;
        }
        if name != "python" {
            topics.extend(topic(name));
            continue;
        }
        let Some(run) = result
            .extra
            .get("python")
            .filter(|run| run["schema"] == 1 && run["status"] == "completed")
        else {
            continue;
        };
        if run["artifacts"].as_array().is_some_and(|a| !a.is_empty()) {
            topics.push("artifacts");
        }
        if run["displays"].as_array().is_some_and(|a| !a.is_empty()) {
            topics.push("presentation");
        }
        if let Some(nested) = run["calls"].as_array().filter(|calls| !calls.is_empty()) {
            for record in nested
                .iter()
                .rev()
                .take(200)
                .filter(|record| record["status"] == "ok")
            {
                let Some(tool) = record["tool"].as_str() else {
                    continue;
                };
                if binding_available(tool, available) {
                    topics.extend(topic(tool));
                }
            }
        } else if topics.is_empty() {
            topics.push("python-code-mode");
        }
    }
    let mut seen = HashSet::new();
    for slug in topics {
        if !seen.insert(slug) {
            continue;
        }
        let id = format!("builtin:capability:refact-{slug}");
        let entry = builtin::get(&id)?;
        if entry.kind != BuiltinSkillKind::Capability
            || !session.skill_load_diagnostics.catalog.offered.contains(&id)
            || session
                .active_skill_instances
                .iter()
                .any(|skill| skill.pin.id == id)
            || messages.iter().rev().any(|m| {
                m.role == "cd_instruction"
                    && m.tool_call_id == MARKER
                    && m.extra.get("guide_id").and_then(|v| v.as_str()) == Some(id.as_str())
                    && (!full || m.extra.get("guide_full").and_then(|v| v.as_bool()) == Some(true))
            })
        {
            continue;
        }
        return Some(Guide {
            id: entry.id,
            full,
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::generation::test_support::{
        run_workflow_first_iteration, workflow_test_provider, write_fake_workflow,
    };
    use crate::ext::skill_activation::activate;
    use refact_chat_api::SkillActivationOrigin;
    use serde_json::json;

    const PYTHON: &str = "builtin:capability:refact-python-code-mode";
    const MCP: &str = "builtin:capability:refact-mcp";

    fn batch(name: &str, nested: serde_json::Value) -> Vec<ChatMessage> {
        let mut assistant = ChatMessage::new("assistant".into(), String::new());
        assistant.tool_calls = Some(vec![serde_json::from_value(json!({
            "id": "call_first", "type": "function", "function": {"name": name, "arguments": "{}"}
        }))
        .unwrap()]);
        let mut answer = ChatMessage::new("tool".into(), "mcp_search and git are just text".into());
        answer.tool_call_id = "call_first".into();
        if name == "python" {
            answer.extra.insert(
                "python".into(),
                json!({
                    "schema": 1, "status":"completed", "calls":nested,
                }),
            );
        }
        vec![assistant, answer]
    }

    #[tokio::test]
    async fn tool_guides_follow_effective_policy_on_the_wire_without_pinning() {
        for (mode, supports_tools, full, hint) in [
            ("off", true, false, false),
            ("index_only", true, false, true),
            ("inject_full", false, false, false),
            ("inject_full", true, true, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("project");
            write_fake_workflow(&root, "refact-python-code-mode");
            std::fs::write(
                root.join(".refact/skills.yaml"),
                format!("auto_trigger: {mode}\n"),
            )
            .unwrap();
            let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
                dir.path().join("cache"),
                dir.path().join("config"),
            )
            .await;
            *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
            let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
            let provider = workflow_test_provider(&app, supports_tools).await;
            crate::yaml_configs::customization_registry::tests::commit_project_registry(
                &gcx, &root,
            )
            .await;
            let session = crate::chat::get_or_create_session_with_trajectory(
                app.clone(),
                &app.chat.sessions,
                "guide-test",
            )
            .await
            .unwrap();
            {
                let mut live = session.lock().await;
                live.thread.mode = "agent".into();
                live.thread.model = "test/review-iteration".into();
                live.thread.include_project_info = false;
                live.thread.auto_compact_enabled = Some(false);
                live.thread.is_title_generated = true;
                live.add_message(crate::chat::prompts::base_system_message());
                live.add_message(ChatMessage::new("user".into(), "Compute a total".into()));
                for message in batch("python", json!([])) {
                    live.add_message(message);
                }
            }
            let wire = run_workflow_first_iteration(&app, &session, provider).await;
            assert_eq!(
                wire.contains("### Reading Code Mode results"),
                full,
                "{mode} {supports_tools}"
            );
            assert_eq!(
                wire.contains(&format!("Related skill: `{PYTHON}`")),
                hint,
                "{mode} {supports_tools}"
            );
            assert!(!wire.contains("FAKE WORKFLOW") && !wire.contains("@include references/"));
            assert!(!wire.contains(MARKER));
            let live = session.lock().await;
            assert_eq!(
                live.messages
                    .iter()
                    .filter(|m| m.tool_call_id == MARKER)
                    .count(),
                usize::from(full || hint)
            );
            assert!(live.active_skill_instances.is_empty());
            assert!(live.thread.primary_skill().is_none());
        }
    }

    #[tokio::test]
    async fn native_and_nested_calls_only_load_offered_guides_once() {
        let mut session = ChatSession::new("guide-routing".into());
        let binding = crate::ext::skill_load_diagnostics::Binding::of(&session.effective_thread());
        session.skill_load_diagnostics.bind(binding);
        session.tool_guide_mode = SkillsAutoTrigger::InjectFull;
        let goals = "builtin:capability:refact-goals";
        let engine = "builtin:capability:refact-engine-operations";
        let available: HashSet<String> = [
            "activate_skill",
            "python",
            "engine",
            "mcp_search",
            "set_goal",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let mut history = batch(
            "python",
            json!([
                {"tool":"mcp_tool_search","status":"ok"},
                {"tool":"engine.chat.get","status":"ok"},
                {"tool":"mcp_tool_search","status":"denied"}
            ]),
        );
        assert!(for_results(&history, &session, &available).is_none());
        session.skill_load_diagnostics.catalog.offered = [MCP, engine, goals, PYTHON]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let guide = for_results(&history, &session, &available).unwrap();
        assert_eq!(guide.id, engine);
        let notice = guide.render().await.unwrap();
        let body = builtin::load_body(engine).unwrap().replace("\r\n", "\n");
        assert!(notice.content.content_text_only().contains(body.trim()));
        history.push(notice);
        assert!(for_results(&history, &session, &available).is_none());
        history.extend(batch(
            "python",
            json!([{"tool":"engine.chat.get","status":"ok"}]),
        ));
        assert!(for_results(&history, &session, &available).is_none());
        history.extend(batch(
            "python",
            json!([{"tool":"mcp_tool_search","status":"ok"}]),
        ));
        assert_eq!(for_results(&history, &session, &available).unwrap().id, MCP);
        let activation = activate(
            &Default::default(),
            MCP,
            SkillActivationOrigin::Model,
            "",
            "guide-routing",
            None,
        )
        .await
        .unwrap();
        session.apply_skill_activation(activation).unwrap();
        assert!(session
            .skill_load_diagnostics
            .catalog
            .offered
            .iter()
            .any(|id| id == MCP));
        assert!(for_results(&history, &session, &available).is_none());
        history.extend(batch("set_goal", json!([])));
        assert_eq!(
            for_results(&history, &session, &available).unwrap().id,
            goals
        );
        history.push(ChatMessage::new(
            "user".into(),
            "That was the old task".into(),
        ));
        assert!(for_results(&history, &session, &available).is_none());
    }

    #[tokio::test]
    async fn full_skill_slots_supply_unpinned_first_party_guidance_once() {
        let mut session = ChatSession::new("full-slots".into());
        session.tool_guide_mode = SkillsAutoTrigger::IndexOnly;
        session.skill_load_diagnostics.catalog.offered = vec![PYTHON.into()];
        session.thread.set_active_skills(
            (0..crate::ext::skill_activation::MAX_ACTIVE_SKILLS)
                .map(|i| refact_chat_api::ActiveSkill {
                    id: format!("guide-{i}"),
                    revision: "r1".into(),
                    arguments: String::new(),
                    origin: SkillActivationOrigin::Model,
                })
                .collect(),
        );
        let available = HashSet::from(["activate_skill".into(), "python".into()]);
        let mut history = batch("python", json!([]));
        let guide = for_results(&history, &session, &available)
            .unwrap()
            .render()
            .await
            .unwrap();
        assert!(guide
            .content
            .content_text_only()
            .contains("### Reading Code Mode results"));
        assert_eq!(session.free_skill_slots(), 0);
        history.push(guide);
        history.extend(batch("python", json!([])));
        assert!(for_results(&history, &session, &available).is_none());
    }

    #[test]
    fn no_guide_from_unmatched_hidden_failed_or_unavailable_calls() {
        let mut session = ChatSession::new("guide-negative".into());
        session.tool_guide_mode = SkillsAutoTrigger::InjectFull;
        session.skill_load_diagnostics.catalog.offered = vec![MCP.into(), PYTHON.into()];
        let mut available: HashSet<String> = ["python", "mcp_search"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let python = batch("python", json!([{"tool":"mcp_tool_search", "status":"ok"}]));
        assert!(for_results(&python, &session, &available).is_none());
        available.insert("activate_skill".into());
        assert_eq!(for_results(&python, &session, &available).unwrap().id, MCP);
        for variant in [
            "wrong id",
            "ui only",
            "failed",
            "unrecognized",
            "denied",
            "no metadata",
        ] {
            let mut history = python.clone();
            let answer = &mut history[1];
            match variant {
                "wrong id" => answer.tool_call_id = "other".into(),
                "ui only" => {
                    answer.extra.insert("_ui_only".into(), true.into());
                }
                "failed" => answer.tool_failed = Some(true),
                "unrecognized" => answer.extra.get_mut("python").unwrap()["schema"] = json!(2),
                "denied" => {
                    answer.extra.get_mut("python").unwrap()["calls"][0]["status"] = json!("denied")
                }
                _ => answer.extra.clear(),
            }
            assert!(
                for_results(&history, &session, &available).is_none(),
                "{variant}"
            );
        }
        available.remove("mcp_search");
        assert!(for_results(&python, &session, &available).is_none());
    }

    #[tokio::test]
    async fn facade_operations_route_through_their_python_namespace() {
        const DESKTOP: &str = "builtin:capability:refact-computer-use";
        const BROWSER: &str = "builtin:capability:refact-browser-visual-qa";
        let mut session = ChatSession::new("guide-facades".into());
        session.tool_guide_mode = SkillsAutoTrigger::InjectFull;
        session.skill_load_diagnostics.catalog.offered =
            vec![DESKTOP.into(), BROWSER.into(), PYTHON.into()];
        let route = |tool: &str, names: &[&str]| {
            let available: HashSet<String> = ["activate_skill", "python"]
                .iter()
                .chain(names)
                .map(|name| name.to_string())
                .collect();
            let history = batch("python", json!([{"tool": tool, "status": "ok"}]));
            for_results(&history, &session, &available).map(|guide| guide.id)
        };
        for (tool, names, expected) in [
            ("desktop_click", &["desktop"][..], Some(DESKTOP)),
            ("desktop_rows", &["chrome", "feeds"][..], None),
            ("feeds_subscribe", &["feeds"][..], Some(BROWSER)),
            ("feeds_subscribe", &["desktop", "browser"][..], None),
            ("chrome", &["chrome"][..], Some(BROWSER)),
            ("chrome", &["browser"][..], Some(BROWSER)),
            ("chrome", &["desktop"][..], None),
            ("browser_open", &["browser"][..], Some(BROWSER)),
            ("browser_open", &["chrome"][..], Some(BROWSER)),
            ("browser_open", &["feeds"][..], None),
            (
                "desktopper_click",
                &["desktop", "desktopper_click"][..],
                None,
            ),
        ] {
            assert_eq!(route(tool, names), expected, "{tool} with {names:?}");
        }

        // The newest recorded operation picks the topic; one guide per batch.
        let available: HashSet<String> = ["activate_skill", "python", "desktop", "feeds"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let mut history = batch(
            "python",
            json!([
                {"tool": "feeds_subscribe", "status": "ok"},
                {"tool": "desktop_click", "status": "ok"},
                {"tool": "desktop_fill", "status": "denied"}
            ]),
        );
        let guide = for_results(&history, &session, &available).unwrap();
        assert_eq!(guide.id, DESKTOP);
        let notice = guide.render().await.unwrap();
        let body = builtin::load_body(DESKTOP).unwrap().replace("\r\n", "\n");
        assert!(notice.content.content_text_only().contains(body.trim()));
        assert!(body.contains("help(\"desktop\")"));
        history.push(notice);
        assert!(for_results(&history, &session, &available).is_none());
        history.extend(batch(
            "python",
            json!([{"tool": "desktop_rows", "status": "ok"}]),
        ));
        assert!(for_results(&history, &session, &available).is_none());
        history.extend(batch(
            "python",
            json!([{"tool": "feeds_get", "status": "ok"}]),
        ));
        assert_eq!(
            for_results(&history, &session, &available).unwrap().id,
            BROWSER
        );
        session.skill_load_diagnostics.catalog.offered = vec![PYTHON.into()];
        let unoffered = batch("python", json!([{"tool": "desktop_click", "status": "ok"}]));
        assert!(for_results(&unoffered, &session, &available).is_none());
    }
}
