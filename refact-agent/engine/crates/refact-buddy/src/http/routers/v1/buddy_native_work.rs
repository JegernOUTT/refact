use refact_chat_api::{GoalStatus, SessionState};
use serde::Serialize;
use crate::app_state::AppState;

#[derive(Serialize)]
pub struct NativeWorkSnapshot {
    status: &'static str,
    truncated: bool,
    project_root: String,
    coverage: &'static str,
    next_cursor: Option<String>,
    sessions: Vec<NativeWorkView>,
    #[serde(skip)]
    verification_deadline: Option<u64>,
}

impl NativeWorkSnapshot {
    pub(crate) fn verification_deadline(&self) -> Option<u64> {
        self.verification_deadline
    }
}

#[derive(Serialize)]
pub struct NativeGoalView {
    version: u32,
    content: String,
    active: bool,
    status: GoalStatus,
    turns_used: u32,
    tokens_used: u64,
    max_turns: Option<u32>,
    max_tokens: Option<u64>,
    latest_verdict: Option<String>,
    gaps: Vec<String>,
    verification_blocked: bool,
    truncated: bool,
}

#[derive(Serialize)]
pub struct NativeAgentView {
    agent_id: String,
    title: String,
    status: String,
    model: String,
    progress: Option<String>,
}

#[derive(Serialize)]
pub struct NativeWorkView {
    chat_id: String,
    title: String,
    model: String,
    state: SessionState,
    persistence_pending: bool,
    goal: Option<NativeGoalView>,
    agents: Vec<NativeAgentView>,
    agents_truncated: bool,
    pending_questions: usize,
    approval_count: usize,
    browser_decision_pending: bool,
    error: Option<String>,
}

fn excerpt(text: &str, limit: usize) -> String {
    crate::buddy::jobs::autonomous_chats::redact_and_cap_text(text, limit)
}

fn project_session(session: &crate::chat::types::ChatSession) -> NativeWorkView {
    let now = chrono::Utc::now().timestamp_millis().max(0) as u64;
    let goal = session.goal.as_ref().map(|goal| {
        let latest = goal.attempts.last();
        NativeGoalView {
            version: goal.version,
            content: excerpt(&goal.content, 4000),
            active: goal.active,
            status: goal.status.clone(),
            turns_used: goal.progress.turns_used,
            tokens_used: goal.progress.tokens_used,
            max_turns: goal.budget.max_turns.filter(|value| *value > 0),
            max_tokens: goal.budget.max_tokens.filter(|value| *value > 0),
            latest_verdict: latest.map(|attempt| excerpt(&attempt.verdict, 80)),
            gaps: latest
                .map(|attempt| {
                    attempt
                        .gaps
                        .iter()
                        .take(10)
                        .map(|gap| excerpt(gap, 500))
                        .collect()
                })
                .unwrap_or_default(),
            verification_blocked: session
                .goal_verification_blocked_until_ms
                .is_some_and(|until| until > now),
            truncated: goal.content.chars().count() > 4000
                || latest.is_some_and(|attempt| {
                    attempt.gaps.len() > 10
                        || attempt.gaps.iter().any(|gap| gap.chars().count() > 500)
                }),
        }
    });
    let mut agents: Vec<_> = session.background_agents.values().collect();
    agents.sort_by(|a, b| a.agent_id.cmp(&b.agent_id));
    let agents_truncated = agents.len() > 20;
    NativeWorkView {
        chat_id: session.chat_id.clone(),
        title: excerpt(&session.thread.title, 240),
        model: session.thread.model.clone(),
        state: session.runtime.state,
        persistence_pending: session.trajectory_dirty,
        goal,
        agents: agents
            .into_iter()
            .take(20)
            .map(|agent| NativeAgentView {
                agent_id: agent.agent_id.clone(),
                title: excerpt(&agent.title, 240),
                status: agent.status.clone(),
                model: agent.model.clone(),
                progress: agent.progress.as_deref().map(|text| excerpt(text, 500)),
            })
            .collect(),
        agents_truncated,
        pending_questions: session
            .pending_questions
            .iter()
            .filter(|question| question.status == refact_chat_api::PendingQuestionStatus::Pending)
            .count(),
        approval_count: session.runtime.pause_reasons.len(),
        browser_decision_pending: session.pending_browser_message.is_some(),
        error: session
            .runtime
            .error
            .as_deref()
            .map(|text| excerpt(text, 1000)),
    }
}

/// Retain at most 100 loaded sessions and 192 KiB of rows; the GUI pages this locally.
pub(crate) async fn build_native_work(app: &AppState, root: &str) -> NativeWorkSnapshot {
    let mut snapshot = NativeWorkSnapshot {
        status: if root.is_empty() {
            "unavailable"
        } else {
            "ready"
        },
        truncated: false,
        project_root: root.into(),
        coverage: "loaded_native_sessions",
        next_cursor: None,
        sessions: Vec::new(),
        verification_deadline: None,
    };
    if root.is_empty() {
        return snapshot;
    }
    let mut rows = super::buddy_decisions::loaded_sessions(app).await;
    let filter = crate::buddy::attribution::BuddyRootFilter::new(
        app.gcx.clone(),
        std::path::Path::new(root),
    )
    .await;
    let mut bytes = 0;
    for (chat_id, session) in rows.drain(..) {
        use super::buddy_decisions::NativeRow;
        match super::buddy_decisions::next_native_row(
            app,
            &filter,
            &chat_id,
            &session,
            snapshot.sessions.len(),
            100,
            std::time::Duration::from_millis(100),
        )
        .await
        {
            Ok(NativeRow::Take(guard)) => {
                let view = project_session(&guard);
                if !super::buddy_decisions::fits_budget(&view, &mut bytes) {
                    snapshot.truncated = true;
                    break;
                }
                if view
                    .goal
                    .as_ref()
                    .is_some_and(|goal| goal.verification_blocked)
                {
                    snapshot.verification_deadline = snapshot
                        .verification_deadline
                        .into_iter()
                        .chain(guard.goal_verification_blocked_until_ms)
                        .min();
                }
                snapshot.sessions.push(view);
            }
            Ok(NativeRow::Skip) => continue,
            Ok(NativeRow::More) => {
                snapshot.truncated = true;
                break;
            }
            Err(()) => {
                snapshot.status = "busy";
                snapshot.sessions.clear();
                return snapshot;
            }
        }
    }
    if snapshot.truncated {
        snapshot.next_cursor = snapshot.sessions.last().map(|view| view.chat_id.clone());
    }
    snapshot
}
