pub use refact_chat_api::goal_role::*;

impl refact_chat_api::goal_role::GoalRoleSession for crate::chat::types::ChatSession {
    fn goal_role_messages(&self) -> &[crate::call_validation::ChatMessage] {
        &self.messages
    }

    fn add_goal_role_message(&mut self, message: crate::call_validation::ChatMessage) {
        self.add_message(message);
    }
}

pub fn try_current_base_goal(
    session: &crate::chat::types::ChatSession,
) -> Result<Option<crate::call_validation::ChatMessage>, String> {
    let projection = session.try_accepted_control_projection()?;
    Ok(refact_chat_api::goal_role::current_base_goal(&projection).cloned())
}

pub fn current_base_goal(
    session: &crate::chat::types::ChatSession,
) -> Option<crate::call_validation::ChatMessage> {
    try_current_base_goal(session).ok().flatten()
}

pub fn synthesize_current_goal(session: &crate::chat::types::ChatSession) -> Option<String> {
    try_synthesize_current_goal(session).ok().flatten()
}

pub fn try_synthesize_current_goal(
    session: &crate::chat::types::ChatSession,
) -> Result<Option<String>, String> {
    let projection = session.try_accepted_control_projection()?;
    Ok(refact_chat_api::goal_role::synthesize_current_goal(
        &projection,
    ))
}

pub fn goal_delta_events(
    session: &crate::chat::types::ChatSession,
) -> Vec<crate::call_validation::ChatMessage> {
    session
        .accepted_control_messages()
        .filter(|message| {
            message.role == "event"
                && message
                    .extra
                    .get("event")
                    .and_then(|event| event.get("subkind"))
                    .and_then(serde_json::Value::as_str)
                    == Some("goal_delta")
                && !is_task_delta(message)
        })
        .collect()
}

pub fn install_goal(
    session: &mut crate::chat::types::ChatSession,
    mode: &str,
    body: &str,
    active: bool,
    budget: refact_chat_api::GoalBudget,
) -> GoalInstallReport {
    let mut projection = match session.try_accepted_control_projection() {
        Ok(projection) => projection,
        Err(error) => {
            tracing::warn!(%error, "Goal installation blocked by invalid active context");
            return GoalInstallReport {
                version: 0,
                supersedes: None,
            };
        }
    };
    if let Some(message) = session
        .post_tool_side_effects
        .iter()
        .chain(
            session
                .pending_deliveries
                .iter()
                .flat_map(|delivery| delivery.messages.iter()),
        )
        .find(|message| message.role == "goal")
    {
        return GoalInstallReport {
            version: message.extra["goal"]["version"].as_u64().unwrap_or(1) as u32,
            supersedes: message.extra["goal"]["supersedes"]
                .as_str()
                .map(str::to_owned),
        };
    }
    let before = projection.messages.len();
    let report =
        refact_chat_api::goal_role::install_goal(&mut projection, mode, body, active, budget);
    for message in projection.messages.into_iter().skip(before) {
        session.add_message(message);
    }
    report
}

pub fn prepare_goal_update(
    session: &crate::chat::types::ChatSession,
    note: Option<&str>,
    plan: Option<&refact_chat_api::GoalPlanMutation>,
    source: &str,
) -> Result<Vec<crate::call_validation::ChatMessage>, String> {
    use refact_chat_api::GoalPlanMutation;
    use serde_json::json;
    let projection = session.try_accepted_control_projection()?;
    let base = refact_chat_api::goal_role::current_base_goal(&projection)
        .ok_or("no goal to update; call set_goal first")?;
    let active = refact_core::active_context::active_context(&session.messages)
        .map_err(|error| error.to_string())?;
    let known = session
        .messages
        .iter()
        .chain(active.messages.iter())
        .chain(session.task_goal_messages.iter().flatten())
        .chain(session.post_tool_side_effects.iter())
        .chain(
            session
                .pending_deliveries
                .iter()
                .flat_map(|d| d.messages.iter()),
        )
        .map(|m| m.message_id.as_str())
        .collect::<std::collections::HashSet<_>>();
    let mut messages = projection
        .messages
        .iter()
        .filter(|m| {
            m.message_id.starts_with("legacy-plan-") && !known.contains(m.message_id.as_str())
        })
        .cloned()
        .collect::<Vec<_>>();
    if let Some(note) = note {
        if note.trim().is_empty() {
            return Err("argument `note` must be non-empty".into());
        }
        messages.push(crate::chat::internal_roles::goal_delta(
            source,
            json!({
                "seq": effective_goal_delta_count(&projection) + 1,
                "goal_id": base.message_id,
            }),
            note,
        ));
    }
    if let Some(plan) = plan {
        let existing = current_goal_plan(
            &projection.messages,
            crate::runtime_settings::plan_projection_limits(),
            true,
        );
        let seq = existing.as_ref().map_or(0, |p| p.delta_count) + 1;
        let message = match plan {
            GoalPlanMutation::Install(plan) => {
                if existing.is_some() {
                    return Err("goal plan already exists; append with update_goal(plan={note: ...}) instead of replacing plan.content".into());
                }
                let meta = goal_plan_metadata(&plan.content, &session.thread.mode)?;
                crate::chat::internal_roles::goal_delta(
                    source,
                    json!({"target":"plan", "goal_id":base.message_id,"seq":0,"plan":meta}),
                    &plan.content,
                )
            }
            GoalPlanMutation::Append(plan) => {
                if existing.is_none() {
                    return Err("no goal plan to update; install with update_goal(plan={content: ...}) before appending plan.note".into());
                }
                if plan.note.trim().is_empty() {
                    return Err("argument `plan.note` must be non-empty".into());
                }
                crate::chat::internal_roles::goal_delta(
                    source,
                    json!({"target":"plan","goal_id":base.message_id,"seq":seq}),
                    &plan.note,
                )
            }
        };
        messages.push(message);
    }
    Ok(messages)
}

pub fn goal_plan_metadata(content: &str, mode: &str) -> Result<serde_json::Value, String> {
    if content.trim().is_empty() {
        return Err("argument `plan.content` must be non-empty".into());
    }
    let message = crate::chat::internal_roles::plan(mode, 1, content, None);
    let mut meta = message.extra["plan"].clone();
    meta["content"] = serde_json::json!(message.content.content_text_only());
    meta["message_id"] = serde_json::json!(message.message_id);
    Ok(meta)
}

pub fn goal_revision(session: &crate::chat::types::ChatSession) -> u64 {
    session
        .try_accepted_control_projection()
        .map(|p| goal_revision_from_messages(&p.messages))
        .unwrap_or_default()
}

pub(crate) fn validate_work_progress(
    session: &crate::chat::types::ChatSession,
    update: &refact_chat_api::goal_progress::WorkProgressUpdate,
) -> Result<(), String> {
    update.validate()?;
    if session.closed {
        return Err("the chat is closed; reopen it before publishing progress".into());
    }
    let goal = session
        .goal
        .as_ref()
        .ok_or("no goal to update; call set_goal first")?;
    if goal.transferred_to.is_some()
        || matches!(&goal.owner, Some(refact_chat_api::GoalOwner::Chat { id }) if id != &session.chat_id)
    {
        return Err("this chat does not own the goal; publish progress from its controller".into());
    }
    let base = try_current_base_goal(session)?.ok_or("no goal to update; call set_goal first")?;
    if goal_version(&base) != Some(goal.version) {
        return Err("goal revision is pending; publish progress after it takes effect".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::types::ChatSession;
    use refact_core::active_context::{make_reconstruction_report, ReconstructionMetadata};

    #[test]
    fn plan_refusals_point_to_the_mutation_valid_for_the_current_goal() {
        use refact_chat_api::{GoalPlanInstall, GoalPlanMutation, GoalPlanNote};

        let mut session = ChatSession::new("plan-updates".into());
        session.install_goal("agent", "Ship safely", true, Default::default());
        let install = GoalPlanMutation::Install(GoalPlanInstall {
            content: "Test first".into(),
        });
        let append = GoalPlanMutation::Append(GoalPlanNote {
            note: "Run checks".into(),
        });
        let prepare = |session: &ChatSession, plan: &GoalPlanMutation| {
            prepare_goal_update(session, None, Some(plan), "tool.update_goal")
        };
        assert!(prepare(&session, &append)
            .unwrap_err()
            .contains("update_goal(plan={content:"));
        for message in prepare(&session, &install).unwrap() {
            session.add_message(message);
        }
        assert!(prepare(&session, &install)
            .unwrap_err()
            .contains("update_goal(plan={note:"));
        let notes = prepare(&session, &append).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].content.content_text_only(), "Run checks");
    }

    #[test]
    fn goal_task_updates_replace_and_clear_without_changing_notes() {
        let mut session = ChatSession::new("task-list".into());
        session.install_goal("agent", "Ship safely", true, Default::default());
        let id = current_base_goal(&session).unwrap().message_id.clone();
        for tasks in [
            serde_json::json!([{"id":"run", "content":"Run tests", "status":"completed"}]),
            serde_json::json!([]),
        ] {
            session.add_message(crate::chat::internal_roles::goal_delta(
                "tool.update_goal",
                serde_json::json!({"target":"tasks", "goal_id":id, "tasks":tasks}),
                "",
            ));
            let wire = serde_json::to_value(session.goal.as_ref().unwrap()).unwrap();
            assert_eq!(wire["tasks"], tasks);
            assert_eq!(wire["content"], "Ship safely");
            let restored: Vec<crate::call_validation::ChatMessage> =
                serde_json::from_value(serde_json::to_value(&session.messages).unwrap()).unwrap();
            let rebuilt = crate::chat::goal_snapshot_from_messages(&restored, None).unwrap();
            assert_eq!(serde_json::to_value(rebuilt.tasks).unwrap(), tasks);
        }
        assert!(goal_delta_events(&session).is_empty());
    }

    /// A version that knows no cleared goals rebuilds one from the row. Its monitor starts turns
    /// for an active goal only.
    #[test]
    fn an_older_version_reads_a_cleared_goal_as_a_stopped_one() {
        let mut session = ChatSession::new("cleared".into());
        session.install_goal("agent", "Ship safely", true, Default::default());
        let row = session.messages.last_mut().unwrap();
        assert!(mark_cleared(row));
        let goal = row.extra.get_mut("goal").unwrap();
        goal.as_object_mut().unwrap().remove("cleared");
        let rebuilt = crate::chat::goal_snapshot_from_messages(&session.messages, None).unwrap();
        assert_eq!(
            (rebuilt.active, rebuilt.status),
            (false, refact_chat_api::GoalStatus::Stopped)
        );
    }

    #[test]
    fn rebuilt_legacy_goal_update_does_not_replay_imported_controls() {
        let mut session = ChatSession::new("planner-update".into());
        let plan = crate::chat::internal_roles::plan("task_planner", 1, "approved plan", None);
        let controls = import_legacy_plan(&[plan]);
        assert!(controls.iter().any(|message| message.role == "goal"));
        session.messages =
            vec![
                make_reconstruction_report(controls.clone(), ReconstructionMetadata::default())
                    .unwrap(),
            ];
        session.task_goal_messages = Some(controls);
        let updates =
            prepare_goal_update(&session, Some("new outcome"), None, "tool.update_goal").unwrap();
        assert_eq!(
            updates.len(),
            1,
            "existing canonical controls were replayed"
        );
        assert_eq!(updates[0].content.content_text_only(), "new outcome");
        assert_eq!(updates[0].extra["event"]["subkind"], "goal_delta");
    }
}

/// The latest of each separate outcome fact recorded for a goal: handed off, accepted, landed
/// and verified on target. Each stands alone; none implies another. What the engine observed is
/// never replaced by a later statement of an agent, which is kept beside it instead.
pub(crate) fn work_facts(goal: Option<&refact_chat_api::GoalSnapshot>) -> serde_json::Value {
    let mut facts = serde_json::Map::new();
    if let Some(goal) = goal {
        for event in &goal.events {
            let Some(kind) = event.kind.strip_prefix("work_") else {
                continue;
            };
            let mut detail = serde_json::from_str::<serde_json::Value>(&event.text)
                .unwrap_or_else(|_| serde_json::json!({"summary": event.text}));
            detail["at_ms"] = serde_json::json!(event.at_ms);
            let observed = detail["provenance"] == "observed";
            match facts.get_mut(kind) {
                Some(current) if !observed && current["provenance"] == "observed" => {
                    current["later_self_report"] = detail;
                }
                _ => {
                    facts.insert(kind.to_owned(), detail);
                }
            }
        }
    }
    serde_json::Value::Object(facts)
}

#[cfg(test)]
mod work_facts_tests {
    use refact_chat_api::{GoalEvent, GoalSnapshot};
    use serde_json::json;

    fn event(at_ms: u64, kind: &str, text: serde_json::Value) -> GoalEvent {
        GoalEvent {
            at_ms,
            kind: kind.into(),
            text: text.to_string(),
        }
    }

    #[test]
    fn an_observed_fact_is_not_shadowed_by_a_later_self_report() {
        let goal = GoalSnapshot {
            events: vec![
                event(
                    1,
                    "work_landed",
                    json!({"candidate": "early", "provenance": "self_reported"}),
                ),
                event(
                    2,
                    "work_landed",
                    json!({"candidate": "a18c", "provenance": "observed"}),
                ),
                event(
                    3,
                    "work_landed",
                    json!({"candidate": "b22d", "provenance": "self_reported"}),
                ),
                event(
                    4,
                    "work_handed_off",
                    json!({"summary": "done", "provenance": "self_reported"}),
                ),
            ],
            ..Default::default()
        };
        let facts = super::work_facts(Some(&goal));
        assert_eq!(facts["landed"]["candidate"], "a18c");
        assert_eq!(facts["landed"]["provenance"], "observed");
        assert_eq!(facts["landed"]["later_self_report"]["candidate"], "b22d");
        assert_eq!(facts["handed_off"]["summary"], "done");
    }
}
