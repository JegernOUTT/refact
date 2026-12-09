use std::collections::VecDeque;
use std::sync::atomic::Ordering;

use parking_lot::Mutex;
use refact_runtime_api::event_bus::{GapReason, Topic};
use serde::Serialize;

use crate::app_state::AppState;
use crate::event_bus_core::{hub::Partition, project_key};
use crate::ext::hooks_runner::{
    read_hook_registrations, HookActivityRecord, HookOutcomeTag, HookRegistration, HookTrust,
    HookVerdictTag, HOOK_ACTIVITY_DEFAULT_LIMIT,
};
use crate::global_context::GlobalContext;

const MAX_RUNS_PER_EVENT: usize = 50;

#[derive(Clone, Serialize)]
struct Registration {
    event: String,
    kind: &'static str,
    trust: HookTrust,
    runs: bool,
    blocked_reason: Option<String>,
}

impl From<HookRegistration> for Registration {
    fn from(record: HookRegistration) -> Self {
        Self {
            event: record.event,
            kind: record.kind,
            trust: record.trust,
            runs: record.runs,
            blocked_reason: record.blocked_reason,
        }
    }
}

#[derive(Clone, Serialize)]
struct Run {
    trust: HookTrust,
    outcome: HookOutcomeTag,
    decided: bool,
}

#[derive(Clone, Serialize)]
struct Activity {
    event: String,
    kind: &'static str,
    verdict: HookVerdictTag,
    runs: Vec<Run>,
    run_count: usize,
    at_ms: u64,
}

impl From<HookActivityRecord> for Activity {
    fn from(record: HookActivityRecord) -> Self {
        let run_count = record.runs.len();
        let decider = record.runs.iter().position(|run| run.decided);
        let mut runs = record.runs.into_iter().enumerate();
        let to_run = |(_, run): (_, crate::ext::hooks_runner::HookRun)| Run {
            trust: run.trust,
            outcome: run.outcome,
            decided: run.decided,
        };
        let mut projected: Vec<_> = runs.by_ref().take(MAX_RUNS_PER_EVENT).map(to_run).collect();
        if let Some(decider) = decider.filter(|&i| i >= MAX_RUNS_PER_EVENT) {
            if let Some(run) = runs.nth(decider - MAX_RUNS_PER_EVENT) {
                projected.pop();
                projected.push(to_run(run));
            }
        }
        Self {
            event: record.event,
            kind: record.kind,
            verdict: record.verdict,
            runs: projected,
            run_count,
            at_ms: record.at_ms,
        }
    }
}

#[derive(Serialize)]
struct Catalog<'a> {
    enabled: bool,
    registrations: &'a [Registration],
    recent: Vec<&'a Activity>,
    registered: usize,
    runnable: usize,
    blocked: usize,
    denials: usize,
    max_recursion_depth: u32,
}

struct Rules {
    project_dir: String,
    enabled: bool,
    registrations: Vec<Registration>,
    max_recursion_depth: u32,
}

#[derive(Default)]
struct State {
    workspace: u64,
    rules: Option<Rules>,
    recent: VecDeque<(String, Activity)>,
}

#[derive(Default)]
pub(crate) struct HookCatalog(Mutex<State>);

impl State {
    fn select_workspace(&mut self, workspace: u64) {
        if self.workspace != workspace {
            *self = Self {
                workspace,
                ..Self::default()
            };
        }
    }

    fn install_rules(&mut self, rules: Rules) {
        self.recent.retain(|(scope, _)| scope == &rules.project_dir);
        self.rules = Some(rules);
    }

    fn record(&mut self, project_dir: &str, activity: Activity) {
        if self
            .rules
            .as_ref()
            .is_some_and(|rules| rules.project_dir != project_dir)
        {
            return;
        }
        if self.recent.len() == HOOK_ACTIVITY_DEFAULT_LIMIT {
            self.recent.pop_back();
        }
        self.recent.push_front((project_dir.to_owned(), activity));
    }

    fn snapshot(&self) -> Option<Catalog<'_>> {
        let rules = self.rules.as_ref()?;
        let runnable = rules
            .registrations
            .iter()
            .filter(|entry| entry.runs)
            .count();
        let registered = rules.registrations.len();
        Some(Catalog {
            enabled: rules.enabled,
            registrations: &rules.registrations,
            recent: self.recent.iter().map(|(_, activity)| activity).collect(),
            registered,
            runnable,
            blocked: registered - runnable,
            denials: self
                .recent
                .iter()
                .filter(|(_, entry)| {
                    matches!(
                        entry.verdict,
                        HookVerdictTag::Deny
                            | HookVerdictTag::RecursionBlocked
                            | HookVerdictTag::RewriteRefused
                    )
                })
                .count(),
            max_recursion_depth: rules.max_recursion_depth,
        })
    }

    fn publish(&self, gcx: &GlobalContext) {
        let Some(snapshot) = self.snapshot() else {
            return;
        };
        let key = project_key(gcx, Topic::CatalogHooks);
        if gcx
            .event_bus
            .replace(Partition::Project, key.clone(), &snapshot)
            .is_err()
        {
            gcx.event_bus
                .invalidate(Partition::Project, key, GapReason::SourceLag);
        }
    }
}

pub(crate) async fn refresh_hook_catalog(app: AppState, generation: u64, workspace: u64) {
    let gcx = app.gcx.clone();
    let project_dir = crate::ext::hooks_runner::get_project_dir_string(app.clone()).await;
    let mut registrations: Vec<_> = read_hook_registrations(app)
        .await
        .into_iter()
        .map(Registration::from)
        .collect();
    registrations.sort_by(|left, right| left.event.cmp(&right.event));
    let rules = Rules {
        project_dir,
        enabled: gcx.hooks_config.enabled,
        registrations,
        max_recursion_depth: gcx.hooks_config.max_recursion_depth,
    };
    let _roots = gcx.documents_state.workspace_folders.lock().unwrap();
    let current = gcx
        .client_state_refresh
        .project_projection_generation
        .lock();
    if *current != generation
        || gcx.client_state.workspace_generation() != workspace
        || gcx.shutdown_flag.load(Ordering::Relaxed)
    {
        return;
    }
    let mut state = gcx.hook_catalog.0.lock();
    state.select_workspace(workspace);
    state.install_rules(rules);
    state.publish(&gcx);
}

pub(crate) fn record_hook_activity(
    gcx: &GlobalContext,
    workspace: u64,
    project_dir: &str,
    record: HookActivityRecord,
) {
    let _roots = gcx.documents_state.workspace_folders.lock().unwrap();
    if gcx.client_state.workspace_generation() != workspace
        || gcx.shutdown_flag.load(Ordering::Relaxed)
    {
        return;
    }
    let mut state = gcx.hook_catalog.0.lock();
    state.select_workspace(workspace);
    state.record(project_dir, record.into());
    state.publish(gcx);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext::hooks_runner::HookRun;

    fn activity(at_ms: u64) -> HookActivityRecord {
        HookActivityRecord {
            event: "PreToolUse".into(),
            kind: "control",
            verdict: HookVerdictTag::Deny,
            decided_by: Some("COMMAND_SENTINEL".into()),
            reason: Some("STDERR_SENTINEL".into()),
            tool: Some("TOOL_SENTINEL".into()),
            runs: vec![HookRun {
                command: "COMMAND_SENTINEL".into(),
                source: "PATH_SENTINEL".into(),
                trust: HookTrust::Global,
                outcome: HookOutcomeTag::Deny,
                detail: Some("STDERR_SENTINEL".into()),
                decided: true,
            }],
            at_ms,
        }
    }

    fn rules(project_dir: &str) -> Rules {
        Rules {
            project_dir: project_dir.into(),
            enabled: true,
            registrations: vec![HookRegistration {
                event: "PreToolUse".into(),
                kind: "control",
                matcher: Some("MATCHER_SENTINEL".into()),
                command: "COMMAND_SENTINEL".into(),
                source: "PATH_SENTINEL".into(),
                trust: HookTrust::Global,
                runs: true,
                blocked_reason: None,
            }
            .into()],
            max_recursion_depth: 2,
        }
    }

    #[test]
    fn project_catalog_keeps_only_active_workspace_records_without_raw_hook_values() {
        let mut state = State::default();
        state.record("/other", activity(1).into());
        state.record("/active", activity(2).into());
        state.install_rules(rules("/active"));
        state.record("/other", activity(3).into());
        let snapshot = serde_json::to_value(state.snapshot().unwrap()).unwrap();
        assert_eq!(snapshot["recent"].as_array().unwrap().len(), 1);
        assert_eq!(snapshot["recent"][0]["at_ms"], 2);
        assert_eq!(snapshot["recent"][0]["runs"][0]["decided"], true);
        assert_eq!(snapshot["denials"], 1);
        assert!(!snapshot.to_string().contains("SENTINEL"));
        state.select_workspace(1);
        assert!(state.snapshot().is_none());
        state.install_rules(rules("/other"));
        assert!(state.snapshot().unwrap().recent.is_empty());
    }

    #[test]
    fn history_and_runs_are_bounded_without_losing_the_decision() {
        let mut state = State::default();
        state.install_rules(rules("/active"));
        for at in 0..=HOOK_ACTIVITY_DEFAULT_LIMIT {
            state.record("/active", activity(at as u64).into());
        }
        let snapshot = state.snapshot().unwrap();
        assert_eq!(snapshot.recent.len(), HOOK_ACTIVITY_DEFAULT_LIMIT);
        assert_eq!(snapshot.recent.last().unwrap().at_ms, 1);
        let mut many = activity(0);
        let mut allow = many.runs[0].clone();
        allow.decided = false;
        many.runs
            .splice(..0, std::iter::repeat_n(allow, MAX_RUNS_PER_EVENT));
        let summary: Activity = many.into();
        assert_eq!(summary.run_count, MAX_RUNS_PER_EVENT + 1);
        assert_eq!(summary.runs.len(), MAX_RUNS_PER_EVENT);
        assert!(summary.runs.last().unwrap().decided);
    }
}
