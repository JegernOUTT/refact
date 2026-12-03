use serde::{Deserialize, Serialize};

use crate::GoalWaitSubject;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkStage {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<StageLink>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case", tag = "kind", deny_unknown_fields)]
pub enum StageLink {
    PlanTask { id: String },
    Criterion { id: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case", tag = "kind", deny_unknown_fields)]
pub enum DecisionOwner {
    Chat { id: String },
    User,
    Check { id: String },
    External { id: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkDecision {
    pub description: String,
    pub owner: DecisionOwner,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BlockerState {
    Blocked,
    Waiting,
    Paused,
    Abandoned,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkBlocker {
    pub description: String,
    pub state: BlockerState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<GoalWaitSubject>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkPosition {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<WorkStage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_decision: Option<WorkDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker: Option<WorkBlocker>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkProgressUpdate {
    pub position: WorkPosition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
}

impl WorkProgressUpdate {
    pub fn validate(&self) -> Result<(), String> {
        fn check(field: &str, value: &str, max: usize) -> Result<(), String> {
            if value.trim().is_empty() || value.chars().take(max + 1).count() > max {
                return Err(format!(
                    "progress.{field} must be non-blank and at most {max} characters"
                ));
            }
            Ok(())
        }

        if let Some(stage) = &self.position.stage {
            check("position.stage.label", &stage.label, 120)?;
            if let Some(
                StageLink::PlanTask {
                    id,
                }
                | StageLink::Criterion {
                    id,
                },
            ) = &stage.link
            {
                check("position.stage.link.id", id, 128)?;
            }
        }
        if let Some(activity) = &self.position.activity {
            check("position.activity", activity, 500)?;
        }
        if let Some(decision) = &self.position.next_decision {
            check(
                "position.next_decision.description",
                &decision.description,
                500,
            )?;
            if let DecisionOwner::Chat {
                id,
            }
            | DecisionOwner::Check {
                id,
            }
            | DecisionOwner::External {
                id,
            } = &decision.owner
            {
                check("position.next_decision.owner.id", id, 256)?;
            }
        }
        if let Some(blocker) = &self.position.blocker {
            check("position.blocker.description", &blocker.description, 500)?;
            if let Some(subject) = &blocker.subject {
                let id = match subject {
                    GoalWaitSubject::Process {
                        process_id,
                    } => Some(process_id),
                    GoalWaitSubject::Child {
                        agent_id,
                    } => Some(agent_id),
                    GoalWaitSubject::Event {
                        name,
                    } => Some(name),
                    GoalWaitSubject::Deadline {
                        ..
                    } => None,
                };
                if let Some(id) = id {
                    check("position.blocker.subject", id, 256)?;
                }
            }
        }
        if let Some(result) = &self.result {
            check("result", result, 500)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkProgressResult {
    pub at_ms: u64,
    pub chat_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    pub goal_content_revision: u64,
    pub result: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkProgress {
    pub position: WorkPosition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_meaningful_progress: Option<WorkProgressResult>,
}

pub fn history(ledger: &[crate::GoalLedgerEntry], version: u32) -> Vec<&crate::GoalLedgerEntry> {
    use crate::GoalLedgerOp;
    let Some(start) = ledger.iter().rposition(|entry| {
        matches!(entry.op, GoalLedgerOp::Installed { version: installed, .. } if installed == version)
    }) else {
        return Vec::new();
    };
    ledger[start + 1..]
        .iter()
        .take_while(|entry| !matches!(entry.op, GoalLedgerOp::Installed { .. }))
        .filter(|entry| matches!(entry.op, GoalLedgerOp::WorkProgressPublished { .. }))
        .collect()
}
