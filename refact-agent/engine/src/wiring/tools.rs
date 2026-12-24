//! The builtin tool seam.
//!
//! Core owns the tool catalog (`tools::tools_list`: availability, modes, MCP proxies and
//! config-subagent tools) and the builtin tools its own code and tests need, but the other builtin
//! tool implementations live in `refact-tools`, a crate above this one (the tools of review, apps
//! and the scheduler live in `refact-features`, and `refact-tools` builds them). `refact_tools::install()`
//! registers them here before the engine starts: every binary calls it and `run_engine` refuses
//! to start without it, so a build that forgets it fails at startup instead of serving an empty
//! catalog. Core's own unit tests cannot install it; they build the catalog from a mirror of the
//! factory (`core_test_tools`) in which the tools that live in `refact-tools` or `refact-features`
//! only report their descriptors.

use std::any::TypeId;
use std::sync::OnceLock;

use crate::tools::tools_description::{Tool, ToolGroup};

/// What is missing when an engine runs without the builtin tools.
pub const BUILTIN_TOOLS_NOT_INSTALLED: &str = "the builtin tools are not installed; call \
    refact_tools::install() before starting the engine";

/// What `refact-tools` provides to the catalog.
pub trait BuiltinToolProvider: Send + Sync + 'static {
    /// The System group in catalog order (`tools_list::builtin_system_tools`).
    fn system_tools(&self, config_path: String) -> Vec<Box<dyn Tool + Send>>;

    /// Every builtin tool group in catalog order, the System group included.
    fn builtin_tool_groups(&self, config_path: String) -> Vec<ToolGroup>;
}

/// The installed provider and the type that implements it.
static PROVIDER: OnceLock<(TypeId, &'static dyn BuiltinToolProvider)> = OnceLock::new();

/// Installs the builtin tools. Installing a provider of the same type again does nothing; a
/// provider of a different type is a wiring bug and panics.
pub fn install<P: BuiltinToolProvider>(provider: &'static P) {
    let provider: &'static dyn BuiltinToolProvider = provider;
    let (installed, _) = *PROVIDER.get_or_init(|| (TypeId::of::<P>(), provider));
    assert!(
        installed == TypeId::of::<P>(),
        "a different builtin tool provider is already installed; refusing {}",
        std::any::type_name::<P>()
    );
}

/// The installed builtin tool provider, if any.
pub fn provider() -> Option<&'static dyn BuiltinToolProvider> {
    PROVIDER.get().map(|(_, provider)| *provider)
}

/// Fails unless the builtin tools are installed.
pub fn require_installed() -> Result<(), String> {
    match provider() {
        Some(_) => Ok(()),
        None => Err(format!("refusing to start: {BUILTIN_TOOLS_NOT_INSTALLED}")),
    }
}

/// The provider the catalog is built from. Without an installed provider this panics with
/// [`BUILTIN_TOOLS_NOT_INSTALLED`], except in core's own unit tests, which use the builtin tools
/// that live in core.
pub(crate) fn installed() -> &'static dyn BuiltinToolProvider {
    if let Some(provider) = provider() {
        return provider;
    }
    #[cfg(test)]
    {
        &core_test_tools::CoreTestTools
    }
    #[cfg(not(test))]
    {
        panic!("{BUILTIN_TOOLS_NOT_INSTALLED}")
    }
}

/// Core's own unit tests cannot install `refact-tools`, so they build the catalog from this
/// mirror of its factory: the builtin tools that live in core, and the others as
/// [`DescriptorOnlyTool`]s that report what `core_test_tool_descriptors.json` records for them
/// (descriptor, configuration, confirmation rules) and fail to run. A test in `refact-tools`
/// compares the mirror's complete output with the installed factory's, so the catalog these tests
/// see has the same tools, groups, order, descriptors and availability inputs as the installed one.
#[cfg(any(test, feature = "test-support"))]
pub mod core_test_tools {
    use std::collections::HashMap;
    use std::sync::{Arc, OnceLock};

    use async_trait::async_trait;
    use serde_json::Value;
    use tokio::sync::Mutex as AMutex;

    use crate::at_commands::at_commands::AtCommandsContext;
    use crate::call_validation::ContextEnum;
    use crate::wiring::integrations::integr_abstract::IntegrationConfirmation;
    use crate::tools::tools_description::{Tool, ToolConfig, ToolDesc, ToolGroup, ToolGroupCategory};

    /// The mirror, as a provider.
    pub struct CoreTestTools;

    impl super::BuiltinToolProvider for CoreTestTools {
        fn system_tools(&self, config_path: String) -> Vec<Box<dyn Tool + Send>> {
            let located = config_path.clone();
            builtin_system_tools(config_path, &mut |name| {
                Box::new(DescriptorOnlyTool::new(name, located.clone()))
            })
        }

        fn builtin_tool_groups(&self, config_path: String) -> Vec<ToolGroup> {
            let located = config_path.clone();
            generic_builtin_tool_groups(config_path, &mut |name| {
                Box::new(DescriptorOnlyTool::new(name, located.clone()))
            })
        }
    }

    /// The mirror with the tools of a crate between core and `refact-tools` built for real:
    /// `real(name, config_path)` returns such a crate's tool by name, and the tools it does not
    /// know stay descriptor-only. `refact-agents-rt`'s tests install it with the agent and
    /// task-board tools, which they run through the catalog the way core's tests did before those
    /// tools left core.
    pub struct CoreTestToolsWith {
        pub real: fn(&'static str, &str) -> Option<Box<dyn Tool + Send>>,
    }

    impl super::BuiltinToolProvider for CoreTestToolsWith {
        fn system_tools(&self, config_path: String) -> Vec<Box<dyn Tool + Send>> {
            let located = config_path.clone();
            builtin_system_tools(config_path, &mut |name| {
                (self.real)(name, &located)
                    .unwrap_or_else(|| Box::new(DescriptorOnlyTool::new(name, located.clone())))
            })
        }

        fn builtin_tool_groups(&self, config_path: String) -> Vec<ToolGroup> {
            let located = config_path.clone();
            generic_builtin_tool_groups(config_path, &mut |name| {
                (self.real)(name, &located)
                    .unwrap_or_else(|| Box::new(DescriptorOnlyTool::new(name, located.clone())))
            })
        }
    }

    /// The builtin tools this mirror only describes (the ones that live above core), in
    /// catalog order. `core_test_tool_descriptors.json` records exactly these.
    pub fn descriptor_only_names() -> Vec<&'static str> {
        let mut names = Vec::new();
        generic_builtin_tool_groups(String::new(), &mut |name| {
            names.push(name);
            Box::new(DescriptorOnlyTool::new(name, String::new()))
        });
        names
    }

    /// Builds the tool that lives in `refact-tools` under this name.
    type Moved<'a> = &'a mut dyn FnMut(&'static str) -> Box<dyn Tool + Send>;

    /// What `refact-tools` reports for one of its tools; a test there keeps
    /// `core_test_tool_descriptors.json` in sync with the tools.
    #[derive(serde::Deserialize)]
    pub(super) struct Descriptor {
        desc: ToolDesc,
        uses_config_path: bool,
        has_config_path: bool,
        depends_on: Vec<String>,
        confirm_deny_rules: Option<IntegrationConfirmation>,
        /// What `config()` returns when the tool ignores its configuration file.
        config: Option<ToolConfig>,
    }

    pub(super) fn descriptors() -> &'static HashMap<String, Descriptor> {
        static DESCRIPTORS: OnceLock<HashMap<String, Descriptor>> = OnceLock::new();
        DESCRIPTORS.get_or_init(|| {
            serde_json::from_str(include_str!("core_test_tool_descriptors.json"))
                .expect("core_test_tool_descriptors.json is valid")
        })
    }

    /// A builtin tool that lives in `refact-tools`, as the catalog sees it.
    pub(super) struct DescriptorOnlyTool {
        name: &'static str,
        config_path: String,
    }

    impl DescriptorOnlyTool {
        pub(super) fn new(name: &'static str, config_path: String) -> Self {
            Self {
                name,
                config_path,
            }
        }

        fn descriptor(&self) -> &'static Descriptor {
            descriptors().get(self.name).unwrap_or_else(|| {
                panic!(
                    "{} is missing from core_test_tool_descriptors.json",
                    self.name
                )
            })
        }
    }

    #[async_trait]
    impl Tool for DescriptorOnlyTool {
        async fn tool_execute(
            &mut self,
            _ccx: Arc<AMutex<AtCommandsContext>>,
            _tool_call_id: &String,
            _args: &HashMap<String, Value>,
        ) -> Result<(bool, Vec<ContextEnum>), String> {
            Err(format!(
                "{} is built by refact-tools; core's unit tests only see its descriptor",
                self.name
            ))
        }

        fn tool_description(&self) -> ToolDesc {
            let descriptor = self.descriptor();
            let mut desc = descriptor.desc.clone();
            if descriptor.uses_config_path {
                desc.source.config_path = self.config_path.clone();
            }
            desc
        }

        fn has_config_path(&self) -> Option<String> {
            self.descriptor()
                .has_config_path
                .then(|| self.config_path.clone())
        }

        fn tool_depends_on(&self) -> Vec<String> {
            self.descriptor().depends_on.clone()
        }

        fn confirm_deny_rules(&self) -> Option<IntegrationConfirmation> {
            self.descriptor().confirm_deny_rules.clone()
        }

        fn config(&self) -> Result<ToolConfig, String> {
            if let Some(config) = self.descriptor().config {
                return Ok(config);
            }
            let desc = self.tool_description();
            crate::tools::tools_description::tool_config_from_yaml(
                &desc.source.config_path,
                &desc.name,
            )
        }
    }

    fn builtin_system_tools(config_path: String, moved: Moved) -> Vec<Box<dyn Tool + Send>> {
        vec![
            moved("manage_mcp"),
            Box::new(crate::tools::tool_python::ToolPython::default()),
            Box::new(crate::tools::tool_shell::ToolShell {
                cfg: crate::tools::tool_shell::SettingsShell {
                    output_filter: crate::postprocessing::pp_command_output::OutputFilter::default(
                    ),
                },
                config_path: config_path.clone(),
            }),
            Box::new(crate::tools::tool_process::ToolProcessStart {
                config_path: config_path.clone(),
            }),
            Box::new(crate::tools::tool_process::ToolProcessList {
                config_path: config_path.clone(),
            }),
            Box::new(crate::tools::tool_process::ToolProcessRead {
                config_path: config_path.clone(),
            }),
            Box::new(crate::tools::tool_process::ToolProcessKill {
                config_path: config_path.clone(),
            }),
            moved("clean_background_processes"),
            moved("process_subscribe"),
            moved("process_write_stdin"),
            Box::new(crate::tools::tool_process::ToolShellServiceAlias {
                config_path: config_path.clone(),
            }),
            Box::new(crate::tools::tool_tool_job::ToolToolJob {
                config_path: config_path.clone(),
            }),
            Box::new(crate::tools::tool_wait::ToolWait {
                config_path: config_path.clone(),
            }),
            moved("schedule"),
            Box::new(crate::tools::tool_pause::ToolPause {
                config_path: config_path.clone(),
            }),
            Box::new(crate::tools::tool_pause::ToolResume {
                config_path: config_path.clone(),
            }),
            moved("add_workspace_folder"),
        ]
    }

    fn generic_builtin_tool_groups(config_path: String, moved: Moved) -> Vec<ToolGroup> {
        let codebase_search_tools: Vec<Box<dyn Tool + Send>> = vec![
            moved("search_symbol_definition"),
            moved("tree"),
            Box::new(crate::tools::tool_cat::ToolCat {
                config_path: config_path.clone(),
            }),
            moved("search_pattern"),
            Box::new(crate::tools::tool_glob::ToolGlob {
                config_path: config_path.clone(),
            }),
            Box::new(crate::tools::tool_codegraph::ToolCodegraphOverview {
                config_path: config_path.clone(),
            }),
            Box::new(crate::tools::tool_codegraph::ToolCodeHealth {
                config_path: config_path.clone(),
            }),
            Box::new(crate::tools::tool_codegraph::ToolGitRisk {
                config_path: config_path.clone(),
            }),
            Box::new(crate::tools::tool_codegraph::ToolCodeWhy {
                config_path: config_path.clone(),
            }),
            Box::new(crate::tools::tool_codegraph::ToolCodeDuplication {
                config_path: config_path.clone(),
            }),
            Box::new(crate::tools::tool_codegraph::ToolDeadCode {
                config_path: config_path.clone(),
            }),
            Box::new(crate::tools::tool_codegraph::ToolSecurityScan {
                config_path: config_path.clone(),
            }),
            Box::new(crate::tools::tool_codegraph::ToolPrBlast {
                config_path: config_path.clone(),
            }),
            Box::new(crate::tools::tool_codegraph::ToolCodeMap {
                config_path: config_path.clone(),
            }),
            moved("design_system"),
        ];

        let codebase_change_tools: Vec<Box<dyn Tool + Send>> = vec![
            Box::new(
                crate::tools::file_edit::tool_create_textdoc::ToolCreateTextDoc {
                    config_path: config_path.clone(),
                },
            ),
            Box::new(
                crate::tools::file_edit::tool_update_textdoc::ToolUpdateTextDoc {
                    config_path: config_path.clone(),
                },
            ),
            Box::new(
                crate::tools::file_edit::tool_update_textdoc_by_lines::ToolUpdateTextDocByLines {
                    config_path: config_path.clone(),
                },
            ),
            Box::new(
                crate::tools::file_edit::tool_update_textdoc_regex::ToolUpdateTextDocRegex {
                    config_path: config_path.clone(),
                },
            ),
            Box::new(
                crate::tools::file_edit::tool_update_textdoc_anchored::ToolUpdateTextDocAnchored {
                    config_path: config_path.clone(),
                },
            ),
            Box::new(crate::tools::file_edit::tool_apply_patch::ToolApplyPatch {
                config_path: config_path.clone(),
            }),
            Box::new(
                crate::tools::file_edit::tool_undo_textdoc::ToolUndoTextDoc {
                    config_path: config_path.clone(),
                },
            ),
            Box::new(crate::tools::tool_rm::ToolRm {
                config_path: config_path.clone(),
            }),
            Box::new(crate::tools::tool_mv::ToolMv {
                config_path: config_path.clone(),
            }),
        ];

        let web_tools: Vec<Box<dyn Tool + Send>> = vec![
            moved("web"),
            moved("web_search"),
            moved("chrome"),
            moved("ui_probe"),
            moved("mark_elements"),
            moved("contrast_audit"),
            moved("image_region"),
            moved("visual_diff"),
        ];

        let system_tools = builtin_system_tools(config_path.clone(), &mut *moved);

        let deep_analysis_tools: Vec<Box<dyn Tool + Send>> = vec![moved("subagent")];

        let knowledge_tools: Vec<Box<dyn Tool + Send>> = vec![
            Box::new(crate::tools::tool_activate_skill::ToolActivateSkill {
                config_path: config_path.clone(),
                only_lent: false,
            }),
            moved("knowledge"),
            moved("create_knowledge"),
            moved("get_trajectory_context"),
            moved("search_trajectories"),
        ];

        let interaction_tools: Vec<Box<dyn Tool + Send>> = vec![
            Box::new(crate::tools::tool_ask_questions::ToolAskQuestions {
                config_path: config_path.clone(),
            }),
            moved("buddy_say"),
            moved("buddy_render_controls"),
            moved("buddy_get_logs"),
            moved("buddy_get_internal_context"),
            moved("buddy_create_issue"),
            moved("buddy_open_view"),
            moved("buddy_open_setup_flow"),
            moved("buddy_create_draft"),
            moved("buddy_launch_investigation"),
            moved("buddy_log_activity"),
            moved("buddy_speak"),
            moved("buddy_runtime_event"),
            moved("buddy_memory_search"),
            moved("buddy_memory_create"),
            moved("buddy_memory_archive"),
            moved("buddy_memory_retag"),
            moved("buddy_memory_merge"),
            moved("buddy_user_pref_list"),
            moved("buddy_user_pref_upsert"),
            moved("buddy_user_pref_remove"),
            moved("refact_engine_clone"),
            moved("refact_engine_search"),
            moved("refact_engine_cat"),
            moved("buddy_open_issue"),
        ];

        let chat_management_tools: Vec<Box<dyn Tool + Send>> = vec![
            moved("set_trajectory_label"),
            Box::new(crate::tools::tool_get_goal::ToolGetGoal::new(
                config_path.clone(),
            )),
            Box::new(crate::tools::tool_set_goal::ToolSetGoal {
                config_path: config_path.clone(),
            }),
            Box::new(crate::tools::tool_update_goal::ToolUpdateGoal {
                config_path: config_path.clone(),
            }),
            Box::new(crate::tools::tool_validate_goal::ToolValidateGoal {
                config_path: config_path.clone(),
            }),
        ];

        let task_tools: Vec<Box<dyn Tool + Send>> = vec![
            moved("task_start"),
            moved("board_get"),
            moved("board_create"),
            moved("board_update"),
            moved("board_move"),
            moved("board_delete"),
            moved("ready_cards"),
            moved("board_claim"),
            moved("board_discover"),
            moved("task_board_authority"),
            moved("board_create_batch"),
            Box::new(crate::tools::tool_task_agent::ToolTaskAgentUpdate::new()),
            Box::new(crate::tools::tool_task_agent::ToolTaskAgentComplete::new()),
            Box::new(crate::tools::tool_task_agent::ToolTaskAgentFail::new()),
            Box::new(crate::tools::tool_task_agent::ToolTaskAssignAgent::new()),
            Box::new(crate::tools::tool_task_spawn_agent::ToolTaskSpawnAgent::new()),
            moved("spawn_ab"),
            moved("pick_ab_winner"),
            moved("spawn_agents_batch"),
            Box::new(crate::tools::tool_task_check_agents::ToolTaskCheckAgents::new()),
            moved("task_overview"),
            moved("agent_diff"),
            moved("agent_pulse"),
            moved("agent_chat_summary"),
            moved("agent_steer"),
            Box::new(crate::tools::tool_agent_planner_qna::ToolAgentAskPlanner::new()),
            Box::new(crate::tools::tool_agent_planner_qna::ToolPlannerReply::new()),
            Box::new(crate::tools::tool_agent_planner_qna::ToolTaskQuestionsList::new()),
            moved("card_comment_add"),
            moved("card_comment_list"),
            moved("task_broadcast"),
            Box::new(crate::tools::tool_agent_lifecycle::ToolCancelAgent::new()),
            Box::new(crate::tools::tool_task_agent_finish::ToolTaskAgentFinish::new()),
            moved("mark_done"),
            moved("mark_failed"),
            moved("finalize_card"),
            moved("mark_done_batch"),
            moved("mark_failed_batch"),
            moved("merge_agent"),
            moved("merge_ready_in_order"),
            moved("restart_agent"),
            moved("task_verify_card"),
            Box::new(crate::tools::tool_task_documents::ToolDocList::new()),
            Box::new(crate::tools::tool_task_documents::ToolDocGet::new()),
            Box::new(crate::tools::tool_task_documents::ToolDocCreate::new()),
            Box::new(crate::tools::tool_task_documents::ToolDocUpdate::new()),
            Box::new(crate::tools::tool_task_documents::ToolDocAppend::new()),
            Box::new(crate::tools::tool_task_documents::ToolDocDelete::new()),
            Box::new(crate::tools::tool_task_documents::ToolDocPin::new()),
            Box::new(crate::tools::tool_task_documents::ToolDocHistory::new()),
            Box::new(crate::tools::tool_task_memory::ToolTaskMemorySave::new()),
            Box::new(crate::tools::tool_task_memory::ToolTaskMemoriesGet::new()),
            Box::new(crate::tools::tool_task_memory::ToolTaskMemorySearch::new()),
            Box::new(crate::tools::tool_task_memory::ToolTaskMemoryPin::new()),
            Box::new(crate::tools::tool_task_memory::ToolTaskMemoryArchive::new()),
            Box::new(crate::tools::tool_task_memory::ToolTaskMemoryUnarchive::new()),
            Box::new(crate::tools::tool_task_memory::ToolTaskMemoryInbox::new()),
            Box::new(crate::tools::tool_task_memory::ToolTaskMemoryTriageDone::new()),
        ];

        let background_agent_tools: Vec<Box<dyn Tool + Send>> = vec![
            Box::new(crate::tools::tool_agent_approval::ToolAgentApproval {
                config_path: config_path.clone(),
            }),
            Box::new(crate::tools::tool_work_overview::ToolWorkOverview {
                config_path: config_path.clone(),
            }),
            moved("organization_list"),
            moved("organization_candidates"),
            moved("organization_apply"),
            moved("organization_status"),
            Box::new(crate::tools::tool_work_inspect::ToolWorkInspect {
                config_path: config_path.clone(),
            }),
            moved("metrics"),
            moved("causal_trace"),
            moved("disagreement_file"),
            moved("disagreement_list"),
            moved("disagreement_adjudicate"),
            moved("claim_record"),
            moved("claim_list"),
            moved("agents_overview"),
            moved("agent_message"),
            moved("agent_peer_grant"),
            moved("team_seat"),
            moved("team_role_grant"),
            moved("progress_report"),
            moved("agent_mailbox"),
            moved("agent_list"),
            moved("agent_status"),
            moved("agent_result"),
            moved("agent_lifecycle"),
            moved("agent_cancel"),
        ];

        let worktree_tools: Vec<Box<dyn Tool + Send>> = vec![
            Box::new(crate::tools::tool_worktree_create::ToolWorktreeCreate),
            Box::new(crate::tools::tool_worktree_merge::ToolWorktreeMerge::new()),
        ];

        let review_tools: Vec<Box<dyn Tool + Send>> = vec![
            moved("review_open"),
            moved("review_read"),
            moved("review_tour"),
            moved("review_finding"),
            moved("review_source"),
            moved("review_reply"),
            moved("review_import_comments"),
            moved("review_outbox"),
            moved("review_prepare_execution"),
            moved("review_record_evidence"),
        ];

        vec![
            ToolGroup {
                name: "Apps".into(),
                description: "App authoring, state, bindings and supervised viewers".into(),
                category: ToolGroupCategory::Builtin,
                tools: vec![
                    moved("app"),
                    moved("app_build"),
                    moved("app_state"),
                    moved("app_binding"),
                    moved("app_layout"),
                    moved("app_view"),
                    moved("app_source"),
                    moved("app_event"),
                    moved("app_inspect"),
                    moved("app_screenshot"),
                ],
            },
            ToolGroup {
                name: "Codebase Search".to_string(),
                description: "Codebase search tools".to_string(),
                category: ToolGroupCategory::Builtin,
                tools: codebase_search_tools,
            },
            ToolGroup {
                name: "Codebase Change".to_string(),
                description: "Codebase modification tools".to_string(),
                category: ToolGroupCategory::Builtin,
                tools: codebase_change_tools,
            },
            ToolGroup {
                name: "Web".to_string(),
                description: "Web tools".to_string(),
                category: ToolGroupCategory::Builtin,
                tools: web_tools,
            },
            ToolGroup {
                name: "System".to_string(),
                description: "System tools".to_string(),
                category: ToolGroupCategory::Builtin,
                tools: system_tools,
            },
            ToolGroup {
                name: "Strategic Planning".to_string(),
                description: "Strategic planning tools".to_string(),
                category: ToolGroupCategory::Builtin,
                tools: deep_analysis_tools,
            },
            ToolGroup {
                name: "Knowledge".to_string(),
                description: "Knowledge tools".to_string(),
                category: ToolGroupCategory::Builtin,
                tools: knowledge_tools,
            },
            ToolGroup {
                name: "Interaction".to_string(),
                description: "User interaction tools".to_string(),
                category: ToolGroupCategory::Builtin,
                tools: interaction_tools,
            },
            ToolGroup {
                name: "Chat Management".to_string(),
                description: "Chat compression and handoff tools".to_string(),
                category: ToolGroupCategory::Builtin,
                tools: chat_management_tools,
            },
            ToolGroup {
                name: "Task Management".to_string(),
                description: "Task workspace and kanban board tools".to_string(),
                category: ToolGroupCategory::Builtin,
                tools: task_tools,
            },
            ToolGroup {
                name: "Background Agents".to_string(),
                description: "Inspect and control background agents spawned by chats".to_string(),
                category: ToolGroupCategory::Builtin,
                tools: background_agent_tools,
            },
            ToolGroup {
                name: "Worktrees".to_string(),
                description: "Worktree lifecycle tools".to_string(),
                category: ToolGroupCategory::Builtin,
                tools: worktree_tools,
            },
            ToolGroup {
                name: "Review".to_string(),
                description: "Durable chat-led review context, annotations, and discussions"
                    .to_string(),
                category: ToolGroupCategory::Builtin,
                tools: review_tools,
            },
            ToolGroup {
                name: "Collaboration".to_string(),
                description: "Threads, reactions and decisions of the current chat".to_string(),
                category: ToolGroupCategory::Builtin,
                tools: vec![
                    moved("list_threads"),
                    moved("read_thread"),
                    moved("add_reaction"),
                    moved("remove_reaction"),
                    moved("list_decisions"),
                    moved("read_decision"),
                    moved("propose_decision"),
                ],
            },
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Core's tests never install the builtin tools: they live in a crate above this one.

    #[test]
    fn startup_check_names_the_missing_install() {
        let error = require_installed().unwrap_err();
        assert!(error.contains("refact_tools::install()"), "{error}");
    }

    #[test]
    fn core_tests_see_every_builtin_tool_but_only_core_ones_run() {
        let names: Vec<String> = crate::tools::tools_list::builtin_tool_descriptions()
            .iter()
            .map(|desc| desc.name.clone())
            .collect();
        let moved = core_test_tools::descriptor_only_names();
        for name in [
            "python",
            "shell",
            "create_textdoc",
            "cat",
            "glob",
            "wait",
            "agent_finish",
            "spawn_agent",
        ] {
            assert!(
                names.iter().any(|candidate| candidate == name),
                "{name} missing: {names:?}"
            );
            assert!(!moved.contains(&name), "{name} lives in core");
        }
        // These live above core: the agent tools in refact-agents-rt, the review, app and
        // schedule tools in refact-features.
        for name in [
            "tree",
            "subagent",
            "chrome",
            "board_get",
            "manage_mcp",
            "search_pattern",
            "merge_agent",
            "agents_overview",
            "app",
            "review_open",
            "schedule",
        ] {
            assert!(moved.contains(&name), "{name}");
        }
        // The file records exactly the tools the mirror only describes, each in the catalog once.
        let mut recorded: Vec<&str> = core_test_tools::descriptors()
            .keys()
            .map(String::as_str)
            .collect();
        recorded.sort_unstable();
        let mut expected = moved.clone();
        expected.sort_unstable();
        assert_eq!(recorded, expected);
        for name in &moved {
            assert_eq!(
                names.iter().filter(|candidate| candidate == name).count(),
                1,
                "{name}"
            );
        }
    }

    #[test]
    fn descriptor_only_tools_report_their_recorded_metadata() {
        let tools =
            core_test_tools::CoreTestTools.system_tools("/missing/builtin_tools.yaml".into());
        let tool = |name: &str| {
            tools
                .iter()
                .find(|tool| tool.tool_description().name == name)
                .unwrap_or_else(|| panic!("{name} missing"))
        };
        // manage_mcp ignores its configuration file; clean_background_processes always asks.
        let config = tool("manage_mcp").config().unwrap();
        assert!(config.enabled && config.allow_parallel.is_none());
        let rules = tool("clean_background_processes")
            .confirm_deny_rules()
            .unwrap();
        assert_eq!(rules.ask_user, ["*"]);
        assert_eq!(
            tool("clean_background_processes")
                .has_config_path()
                .as_deref(),
            Some("/missing/builtin_tools.yaml")
        );
    }

    #[tokio::test]
    async fn a_tool_that_lives_in_refact_tools_fails_to_run_in_core_tests() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = crate::app_state::AppState::from_gcx(gcx).await;
        let ccx = std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::at_commands::at_commands::AtCommandsContext::new_from_app(
                app,
                4096,
                20,
                false,
                vec![],
                "chat".to_string(),
                None,
                "model".to_string(),
                None,
                None,
            )
            .await,
        ));
        let mut tree = core_test_tools::DescriptorOnlyTool::new("tree", String::new());
        assert_eq!(tree.tool_description().name, "tree");
        let error = tree
            .tool_execute(ccx, &"call".to_string(), &std::collections::HashMap::new())
            .await
            .unwrap_err();
        assert!(error.contains("refact-tools"), "{error}");
    }
}
