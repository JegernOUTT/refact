use std::collections::VecDeque;
use std::sync::atomic::Ordering;

use parking_lot::Mutex;
use refact_runtime_api::event_bus::{GapReason, Topic};
use serde::Serialize;

use crate::app_state::AppState;
use crate::event_bus_core::{hub::Partition, project_key};
use crate::ext::hooks_runner::{
    read_hook_registrations, HookActivityRecord, HookOutcomeTag, HookRegistration, HookTrust,
    HookVerdictTag,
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
        if self.recent.len() == super::hooks_runner::HOOK_ACTIVITY_DEFAULT_LIMIT {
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

/// Records a hook outcome on the project catalog the Hooks panel shows. `project_dir` is the
/// normalized project of the engine-captured `HookActivityOwner`, never a payload field; events
/// without an owner never reach here. The catalog covers the workspace's primary root only: its
/// rules are installed for `get_project_dir_string()`, so activity attributed to any other root is
/// not shown here and its verdicts stay in the global hook log. Per-root catalogs are a follow-up.
pub(crate) fn record_hook_activity(
    gcx: &GlobalContext,
    project_dir: &str,
    record: HookActivityRecord,
) {
    let _roots = gcx.documents_state.workspace_folders.lock().unwrap();
    if gcx.shutdown_flag.load(Ordering::Relaxed) {
        return;
    }
    let mut state = gcx.hook_catalog.0.lock();
    if state.workspace != gcx.client_state.workspace_generation()
        || state
            .rules
            .as_ref()
            .is_none_or(|rules| rules.project_dir != project_dir)
    {
        return;
    }
    state.record(project_dir, record.into());
    state.publish(gcx);
}

pub async fn refresh_hook_catalog(app: AppState, generation: u64, workspace: u64) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext::hooks_runner::{HookRun, HOOK_ACTIVITY_DEFAULT_LIMIT};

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

/// Fixtures for tests that read the published `catalog.hooks` topic, shared with `chat::tools`
/// tests that drive real tool executions.
#[cfg(all(test, unix))]
pub(crate) mod test_support {
    use super::*;
    use crate::ext::hooks_runner::{HookActivityOwner, HookPayload};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    /// The catalog.hooks snapshot a subscriber receives, not the catalog's in-memory state.
    pub(crate) async fn published_catalog(gcx: &GlobalContext) -> serde_json::Value {
        use crate::event_bus_core::hub::Principal;
        use refact_runtime_api::event_bus::{
            ControlEnvelope, ControlRecord, ControlRequest, DataType, Identity, Interest,
            WireRecord,
        };
        let principal = Principal::new("hooks-panel".into());
        let mut conn = gcx
            .event_bus
            .open(
                principal.clone(),
                Identity::Worker {
                    instance_id: "hooks-panel".into(),
                    project_id: crate::event_bus_core::project_id(gcx).into(),
                },
            )
            .unwrap();
        let Some(WireRecord::Control(ControlEnvelope {
            record: ControlRecord::Hello(hello),
            ..
        })) = conn.next().await
        else {
            panic!("hello first");
        };
        let key = project_key(gcx, Topic::CatalogHooks);
        let request = ControlRequest {
            connection_id: hello.connection_id,
            request_id: 1,
            replace: Some(vec![Interest {
                topic: key.topic,
                scope: key.scope.clone(),
                cursor: None,
                credits: None,
            }]),
            reset: None,
        };
        gcx.event_bus
            .commit(&principal, request, |_| Ok(Partition::Project))
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                match conn.next().await {
                    Some(WireRecord::Data(frame)) if frame.data_type == DataType::Snapshot => {
                        return frame.payload;
                    }
                    Some(WireRecord::Control(_)) => continue,
                    other => panic!("expected the published hooks catalog, got {other:?}"),
                }
            }
        })
        .await
        .expect("the hooks catalog was published")
    }

    /// One command hook for `event` in the hooks file of `dir`.
    pub(crate) fn write_hooks(dir: &Path, event: &str, command: &str) {
        std::fs::create_dir_all(dir).unwrap();
        let mut events = serde_json::Map::new();
        events.insert(
            event.into(),
            serde_json::json!([{"hooks": [{"type": "command", "command": command}]}]),
        );
        let hooks = serde_json::json!({ "hooks": events });
        std::fs::write(dir.join("hooks.yaml"), hooks.to_string()).unwrap();
    }

    /// An app whose workspace roots are `roots`, all trusted, with its hook catalog published.
    /// Global hooks live in `base/config`.
    pub(crate) async fn hooks_app(base: &Path, roots: &[PathBuf]) -> AppState {
        hooks_app_enabled(base, roots, true).await
    }

    /// `hooks_app` with hooks `enabled` or disabled in the privacy settings.
    pub(crate) async fn hooks_app_enabled(
        base: &Path,
        roots: &[PathBuf],
        enabled: bool,
    ) -> AppState {
        let config = base.join("config");
        std::fs::create_dir_all(&config).unwrap();
        for root in roots {
            std::fs::create_dir_all(root).unwrap();
        }
        let mut gcx =
            crate::global_context::tests::make_test_gcx_with_dirs(base.join("cache"), config).await;
        {
            let gcx = Arc::get_mut(&mut gcx).unwrap();
            gcx.hooks_config.enabled = enabled;
            gcx.hooks_config.trusted_projects = roots
                .iter()
                .map(|root| root.to_string_lossy().into_owned())
                .collect();
        }
        *gcx.documents_state.workspace_folders.lock().unwrap() = roots.to_vec();
        let app = AppState::from_gcx(gcx).await;
        let generation = *app
            .gcx
            .client_state_refresh
            .project_projection_generation
            .lock();
        let workspace_generation = app.gcx.client_state.workspace_generation();
        refresh_hook_catalog(app.clone(), generation, workspace_generation).await;
        app
    }

    /// Registers a live chat whose scope is `project_root` or `worktree`, and returns the owner the
    /// engine captures from that session for the hook events it starts (not yet resolved).
    pub(crate) async fn live_owner(
        app: &AppState,
        id: &str,
        project_root: Option<&Path>,
        worktree: Option<crate::worktrees::types::WorktreeMeta>,
    ) -> HookActivityOwner {
        let mut session = crate::chat::types::ChatSession::new(id.into());
        session.work_project_root = project_root.map(Path::to_path_buf);
        session.thread.worktree = worktree;
        session.publish_scope_binding();
        let scope = crate::yaml_configs::mode_scope::ScopeBinding::of(&session);
        app.gcx
            .chat_sessions
            .write()
            .await
            .insert(id.into(), Arc::new(tokio::sync::Mutex::new(session)));
        HookActivityOwner::capture(scope)
    }

    pub(crate) fn worktree_of(root: &Path, source: &Path) -> crate::worktrees::types::WorktreeMeta {
        crate::worktrees::types::WorktreeMeta {
            id: "wt-hooks".into(),
            kind: "chat".into(),
            root: root.to_path_buf(),
            source_workspace_root: source.to_path_buf(),
            repo_root: source.to_path_buf(),
            branch: None,
            base_branch: None,
            base_commit: None,
            task_id: None,
            card_id: None,
            agent_id: None,
            enforce: false,
        }
    }

    pub(crate) fn pre_tool_use(chat_id: &str, project_dir: &str) -> HookPayload {
        HookPayload::new(
            &crate::ext::hooks::HookEvent::PreToolUse,
            chat_id.into(),
            project_dir.into(),
        )
        .with_tool("shell", Some(serde_json::json!({"command": "ls"})))
    }
}

#[cfg(all(test, unix))]
mod published_tests {
    use super::test_support::*;
    use crate::ext::hooks::HookEvent;
    use crate::ext::hooks_runner::{
        clear_hook_cache_for_tests, get_project_dir_string, hook_activity, run_control_hooks,
        ControlVerdict, HookVerdictTag,
    };

    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn only_engine_credited_events_reach_the_catalog_whatever_the_payload_names() {
        clear_hook_cache_for_tests();
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        write_hooks(
            &base.join("config"),
            "PreToolUse",
            "echo blocked >&2; exit 2",
        );
        let workspace = base.join("workspace");
        let app = hooks_app(&base, std::slice::from_ref(&workspace)).await;
        let owner = live_owner(&app, "own-chat", Some(&workspace), None).await;
        let other = base.join("other").to_string_lossy().to_string();
        let project = workspace.to_string_lossy().to_string();

        // Credited by the engine, the event lands in the owner's catalog whatever project the
        // payload names; naming the live chat without an engine-captured owner lands nowhere.
        for payload in [
            pre_tool_use("own-chat", &other).credited_to(Some(owner)),
            pre_tool_use("own-chat", &project),
        ] {
            assert!(matches!(
                run_control_hooks(app.clone(), HookEvent::PreToolUse, payload).await,
                ControlVerdict::Deny(_)
            ));
        }

        let snapshot = published_catalog(&app.gcx).await;
        assert_eq!(snapshot["denials"], 1, "{snapshot}");
        assert_eq!(
            snapshot["recent"].as_array().unwrap().len(),
            1,
            "{snapshot}"
        );
        assert_eq!(snapshot["recent"][0]["event"], "PreToolUse", "{snapshot}");
        assert_eq!(snapshot["recent"][0]["verdict"], "deny");
        assert_eq!(
            hook_activity().recent(10).len(),
            2,
            "both stay in the global hook log"
        );
        let mut keys: Vec<_> = snapshot.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "blocked",
                "denials",
                "enabled",
                "max_recursion_depth",
                "recent",
                "registered",
                "registrations",
                "runnable"
            ]
        );
    }

    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn a_root_hook_decision_is_published_for_its_own_root_only() {
        clear_hook_cache_for_tests();
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let (a, b) = (base.join("a"), base.join("b"));
        write_hooks(&a.join(".refact"), "PreToolUse", "exit 0");
        write_hooks(
            &b.join(".refact"),
            "PreToolUse",
            "echo blocked by b >&2; exit 2",
        );
        let app = hooks_app(&base, &[a.clone(), b.clone()]).await;
        let owner = live_owner(&app, "a-chat", Some(&a), None).await;
        // Every chat in the workspace labels its hook payloads with the first root.
        let project = get_project_dir_string(app.clone()).await;
        assert_eq!(project, a.to_string_lossy());

        let verdict = run_control_hooks(
            app.clone(),
            HookEvent::PreToolUse,
            pre_tool_use("a-chat", &project).credited_to(Some(owner)),
        )
        .await;
        assert!(
            matches!(verdict, ControlVerdict::Deny(_)),
            "b's hook decides the call"
        );

        // The first root's catalog shows only what its own hook answered, not b's denial.
        let snapshot = published_catalog(&app.gcx).await;
        assert_eq!(snapshot["denials"], 0, "{snapshot}");
        let recent = snapshot["recent"].as_array().unwrap();
        assert_eq!(recent.len(), 1, "{snapshot}");
        assert_eq!(recent[0]["verdict"], "allow", "{snapshot}");
        assert_eq!(
            recent[0]["runs"],
            serde_json::json!([{"trust": "trusted_project", "outcome": "allow", "decided": false}]),
            "{snapshot}"
        );
    }

    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn a_worktree_chat_of_the_primary_root_shows_its_global_and_undecided_activity() {
        clear_hook_cache_for_tests();
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        write_hooks(
            &base.join("config"),
            "PreToolUse",
            "echo blocked >&2; exit 2",
        );
        let a = base.join("a");
        let checkout = base.join("worktrees").join("a-feature");
        std::fs::create_dir_all(&checkout).unwrap();
        let app = hooks_app(&base, std::slice::from_ref(&a)).await;
        let owner = live_owner(
            &app,
            "worktree-chat",
            None,
            Some(worktree_of(&checkout, &a)),
        )
        .await;
        // Hooks of a worktree chat run in its checkout; the activity is still the source root's.
        let in_checkout = checkout.to_string_lossy().to_string();

        let denied = run_control_hooks(
            app.clone(),
            HookEvent::PreToolUse,
            pre_tool_use("worktree-chat", &in_checkout).credited_to(Some(owner.clone())),
        )
        .await;
        assert!(matches!(denied, ControlVerdict::Deny(_)));
        let too_deep = pre_tool_use("worktree-chat", &in_checkout)
            .with_depth(50)
            .credited_to(Some(owner));
        let stopped = run_control_hooks(app.clone(), HookEvent::PreToolUse, too_deep).await;
        assert!(matches!(stopped, ControlVerdict::Deny(_)));

        let snapshot = published_catalog(&app.gcx).await;
        assert_eq!(snapshot["denials"], 2, "{snapshot}");
        let recent = snapshot["recent"].as_array().unwrap();
        assert_eq!(recent.len(), 2, "{snapshot}");
        assert_eq!(recent[0]["verdict"], "recursion_blocked", "{snapshot}");
        assert_eq!(recent[0]["runs"], serde_json::json!([]), "{snapshot}");
        assert_eq!(recent[1]["verdict"], "deny", "{snapshot}");
        assert_eq!(
            recent[1]["runs"],
            serde_json::json!([{"trust": "global", "outcome": "deny", "decided": true}]),
            "{snapshot}"
        );
    }

    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn a_chat_pinned_to_another_root_shows_nothing_in_the_primary_catalog() {
        clear_hook_cache_for_tests();
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let (a, b) = (base.join("a"), base.join("b"));
        write_hooks(
            &base.join("config"),
            "PreToolUse",
            "echo blocked >&2; exit 2",
        );
        write_hooks(
            &a.join(".refact"),
            "PreToolUse",
            "echo blocked by a >&2; exit 2",
        );
        let app = hooks_app(&base, &[a.clone(), b.clone()]).await;
        let owner = live_owner(&app, "b-chat", Some(&b), None).await;
        // Even labelled with the primary root, as tool calls label every payload.
        let primary = get_project_dir_string(app.clone()).await;

        let verdict = run_control_hooks(
            app.clone(),
            HookEvent::PreToolUse,
            pre_tool_use("b-chat", &primary).credited_to(Some(owner)),
        )
        .await;
        assert!(matches!(verdict, ControlVerdict::Deny(_)));

        let snapshot = published_catalog(&app.gcx).await;
        assert_eq!(snapshot["denials"], 0, "{snapshot}");
        assert_eq!(snapshot["recent"], serde_json::json!([]), "{snapshot}");
    }

    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn an_owner_replaced_while_its_hook_runs_is_not_credited() {
        clear_hook_cache_for_tests();
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let (a, b) = (base.join("a"), base.join("b"));
        let (started, gate) = (base.join("started"), base.join("gate"));
        // The hook reports that it runs, then waits for the test before it denies.
        let command = format!(
            "touch '{}'; while [ ! -e '{}' ]; do sleep 0.02; done; echo blocked >&2; exit 2",
            started.display(),
            gate.display()
        );
        write_hooks(&base.join("config"), "PreToolUse", &command);
        let app = hooks_app(&base, &[a.clone(), b.clone()]).await;
        // The engine credits the event to the owner that started it: a chat pinned to b.
        let owner = live_owner(&app, "swapped-chat", Some(&b), None).await;
        let primary = a.to_string_lossy().to_string();
        let running = tokio::spawn(run_control_hooks(
            app.clone(),
            HookEvent::PreToolUse,
            pre_tool_use("swapped-chat", &primary).credited_to(Some(owner)),
        ));
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !started.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the hook started");
        // While the hook runs, another owner of the same chat id takes over, in the primary root.
        live_owner(&app, "swapped-chat", Some(&a), None).await;
        std::fs::write(&gate, b"").unwrap();
        assert!(matches!(running.await.unwrap(), ControlVerdict::Deny(_)));

        let snapshot = published_catalog(&app.gcx).await;
        assert_eq!(snapshot["recent"], serde_json::json!([]), "{snapshot}");
        assert!(hook_activity()
            .recent(10)
            .iter()
            .any(|record| record.event == "PreToolUse" && record.verdict == HookVerdictTag::Deny));
    }

    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn an_owner_is_resolved_only_once_a_record_is_credited_and_once_for_all_its_events() {
        use crate::ext::hooks_runner::{
            apply_credited_permission_decision, run_observation_hooks, HookActivityOwner,
            HookPayload, PermissionDecisionRequest,
        };
        clear_hook_cache_for_tests();
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let ran = base.join("ran");
        // The only hook: PreToolUse calls of the `cat` tool, which it records and denies.
        let command = format!("touch '{}'; echo blocked >&2; exit 2", ran.display());
        let hooks = serde_json::json!({"hooks": {"PreToolUse": [
            {"matcher": "^cat$", "hooks": [{"type": "command", "command": command}]}
        ]}});
        let side = |name: &str| {
            let dir = base.join(name);
            std::fs::create_dir_all(dir.join("config")).unwrap();
            std::fs::write(dir.join("config").join("hooks.yaml"), hooks.to_string()).unwrap();
            (dir.clone(), dir.join("workspace"))
        };
        let call = |tool: &str, owner: &HookActivityOwner| {
            pre_tool_use("owned-chat", "")
                .with_tool(tool, None)
                .credited_to(Some(owner.clone()))
        };
        // The other invocations a chat starts: an observation event and a permission decision.
        let others = |app: &crate::app_state::AppState, owner: &HookActivityOwner| {
            let stop = HookPayload::new(&HookEvent::Stop, "owned-chat".into(), String::new())
                .credited_to(Some(owner.clone()));
            let decision = PermissionDecisionRequest {
                tool_name: "cat".into(),
                tool_input: serde_json::json!({}),
                accepted: true,
                source: "user_confirmation".into(),
                request_id: None,
                tool_call_id: "call".into(),
                reason_type: "confirmation".into(),
            };
            let (app, owner) = (app.clone(), owner.clone());
            async move {
                run_observation_hooks(app.clone(), HookEvent::Stop, stop).await;
                let (owner, chat) = (Some(owner), "owned-chat".to_string());
                let decided =
                    apply_credited_permission_decision(app, owner, chat, String::new(), decision);
                assert!(decided.await.accepted);
            }
        };

        // Hooks disabled: no hook is selected, so the owner is never normalized.
        let (dir, workspace) = side("disabled");
        let app = hooks_app_enabled(&dir, std::slice::from_ref(&workspace), false).await;
        let owner = live_owner(&app, "owned-chat", Some(&workspace), None).await;
        let verdict = run_control_hooks(app.clone(), HookEvent::PreToolUse, call("cat", &owner));
        assert_eq!(verdict.await, ControlVerdict::Allow);
        others(&app, &owner).await;
        assert!(!ran.exists());
        assert_eq!(owner.resolutions(), 0, "hooks are disabled");

        // Hooks enabled, but nothing matches: neither the tool nor the other events.
        let (dir, workspace) = side("enabled");
        let app = hooks_app(&dir, std::slice::from_ref(&workspace)).await;
        let owner = live_owner(&app, "owned-chat", Some(&workspace), None).await;
        let verdict = run_control_hooks(app.clone(), HookEvent::PreToolUse, call("shell", &owner));
        assert_eq!(verdict.await, ControlVerdict::Allow);
        others(&app, &owner).await;
        assert!(!ran.exists());
        assert_eq!(owner.resolutions(), 0, "no hook matched");

        // A record credited to the owner resolves it, once for all the events it starts.
        for _ in 0..2 {
            let payload = call("cat", &owner);
            let verdict = run_control_hooks(app.clone(), HookEvent::PreToolUse, payload).await;
            assert!(matches!(verdict, ControlVerdict::Deny(_)));
        }
        assert!(ran.exists());
        assert_eq!(owner.resolutions(), 1);
        let snapshot = published_catalog(&app.gcx).await;
        assert_eq!(snapshot["denials"], 2, "{snapshot}");
    }
}
