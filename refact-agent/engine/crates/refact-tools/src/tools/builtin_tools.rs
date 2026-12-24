//! The builtin tool factory: every builtin tool group in catalog order, the System group
//! included. Core's catalog (`tools_list`) builds from it once [`crate::install`] registers
//! [`BuiltinTools`]; the factory also constructs the builtin tools that stay in core.

use crate::tools::tools_description::{Tool, ToolGroup, ToolGroupCategory};

/// The provider [`crate::install`] registers with `refact_lsp::wiring::tools`.
pub(crate) struct BuiltinTools;

impl refact_lsp::wiring::tools::BuiltinToolProvider for BuiltinTools {
    fn system_tools(&self, config_path: String) -> Vec<Box<dyn Tool + Send>> {
        builtin_system_tools(config_path)
    }

    fn builtin_tool_groups(&self, config_path: String) -> Vec<ToolGroup> {
        generic_builtin_tool_groups(config_path)
    }
}

pub(crate) fn builtin_system_tools(config_path: String) -> Vec<Box<dyn Tool + Send>> {
    vec![
        Box::new(crate::tools::tool_manage_mcp::ToolManageMcp),
        Box::new(crate::tools::tool_python::ToolPython::default()),
        Box::new(crate::tools::tool_shell::ToolShell {
            cfg: crate::tools::tool_shell::SettingsShell {
                output_filter: crate::postprocessing::pp_command_output::OutputFilter::default(),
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
        Box::new(
            crate::tools::tool_clean_background_processes::ToolCleanBackgroundProcesses {
                config_path: config_path.clone(),
            },
        ),
        Box::new(crate::tools::tool_process_subscribe::ToolProcessSubscribe {
            config_path: config_path.clone(),
        }),
        Box::new(
            crate::tools::tool_process_write_stdin::ToolProcessWriteStdin {
                config_path: config_path.clone(),
            },
        ),
        Box::new(crate::tools::tool_process::ToolShellServiceAlias {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_tool_job::ToolToolJob {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_wait::ToolWait {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_schedule::ToolSchedule::new(
            config_path.clone(),
        )),
        Box::new(crate::tools::tool_pause::ToolPause {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_pause::ToolResume {
            config_path: config_path.clone(),
        }),
        Box::new(
            crate::tools::tool_add_workspace_folder::ToolAddWorkspaceFolder {
                config_path: config_path.clone(),
            },
        ),
    ]
}

pub(crate) fn generic_builtin_tool_groups(config_path: String) -> Vec<ToolGroup> {
    let codebase_search_tools: Vec<Box<dyn Tool + Send>> = vec![
        Box::new(crate::tools::tool_ast_definition::ToolAstDefinition {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_tree::ToolTree {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_cat::ToolCat {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_regex_search::ToolRegexSearch {
            config_path: config_path.clone(),
        }),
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
        Box::new(crate::tools::tool_design_system::ToolDesignSystem {
            config_path: config_path.clone(),
        }),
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
        Box::new(crate::tools::tool_web::ToolWeb {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_web_search::ToolWebSearch {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_chrome::ToolChrome {
            config_path: config_path.clone(),
            ..Default::default()
        }),
        Box::new(crate::tools::tool_ui_probe::ToolUiProbe {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_mark_elements::ToolMarkElements {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_contrast_audit::ToolContrastAudit {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_image_region::ToolImageRegion {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_visual_diff::ToolVisualDiff {
            config_path: config_path.clone(),
        }),
    ];

    let system_tools = builtin_system_tools(config_path.clone());

    let deep_analysis_tools: Vec<Box<dyn Tool + Send>> =
        vec![Box::new(crate::tools::tool_subagent::ToolSubagent {
            config_path: config_path.clone(),
        })];

    let knowledge_tools: Vec<Box<dyn Tool + Send>> = vec![
        Box::new(crate::tools::tool_activate_skill::ToolActivateSkill {
            config_path: config_path.clone(),
            only_lent: false,
        }),
        Box::new(crate::tools::tool_knowledge::ToolGetKnowledge {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_create_knowledge::ToolCreateKnowledge {
            config_path: config_path.clone(),
        }),
        Box::new(
            crate::tools::tool_trajectory_context::ToolTrajectoryContext {
                config_path: config_path.clone(),
            },
        ),
        Box::new(
            crate::tools::tool_search_trajectories::ToolSearchTrajectories {
                config_path: config_path.clone(),
            },
        ),
    ];

    let interaction_tools: Vec<Box<dyn Tool + Send>> = vec![
        Box::new(crate::tools::tool_ask_questions::ToolAskQuestions {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_buddy_say::ToolBuddySay {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_buddy_say::ToolBuddyRenderControls {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_buddy_get_logs::ToolBuddyGetLogs {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_buddy_get_context::ToolBuddyGetContext {
            config_path: config_path.clone(),
        }),
        Box::new(
            crate::tools::tool_buddy_create_issue::ToolBuddyCreateIssue {
                config_path: config_path.clone(),
            },
        ),
        Box::new(crate::tools::tool_buddy_open_view::ToolBuddyOpenView {
            config_path: config_path.clone(),
        }),
        Box::new(
            crate::tools::tool_buddy_open_setup_flow::ToolBuddyOpenSetupFlow {
                config_path: config_path.clone(),
            },
        ),
        Box::new(
            crate::tools::tool_buddy_create_draft::ToolBuddyCreateDraft {
                config_path: config_path.clone(),
            },
        ),
        Box::new(
            crate::tools::tool_buddy_launch_investigation::ToolBuddyLaunchInvestigation {
                config_path: config_path.clone(),
            },
        ),
        Box::new(crate::tools::buddy::surface::ToolBuddyLogActivity {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::buddy::surface::ToolBuddySpeak {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::buddy::surface::ToolBuddyRuntimeEvent {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::buddy::memory::ToolBuddyMemorySearch {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::buddy::memory::ToolBuddyMemoryCreate {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::buddy::memory::ToolBuddyMemoryArchive {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::buddy::memory::ToolBuddyMemoryRetag {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::buddy::memory::ToolBuddyMemoryMerge {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::buddy::user_prefs::ToolBuddyUserPrefList {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::buddy::user_prefs::ToolBuddyUserPrefUpsert {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::buddy::user_prefs::ToolBuddyUserPrefRemove {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::buddy::refact_engine::ToolRefactEngineClone {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::buddy::refact_engine::ToolRefactEngineSearch {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::buddy::refact_engine::ToolRefactEngineCat {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::buddy::integrations::ToolBuddyOpenIssue {
            config_path: config_path.clone(),
        }),
    ];

    let chat_management_tools: Vec<Box<dyn Tool + Send>> = vec![
        Box::new(
            crate::tools::tool_set_trajectory_label::ToolSetTrajectoryLabel {
                config_path: config_path.clone(),
            },
        ),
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
        Box::new(crate::tools::tool_task_init::ToolTaskInit::new()),
        Box::new(crate::tools::tool_task_board::ToolTaskBoardGet::new()),
        Box::new(crate::tools::tool_task_board::ToolTaskBoardCreateCard::new()),
        Box::new(crate::tools::tool_task_board::ToolTaskBoardUpdateCard::new()),
        Box::new(crate::tools::tool_task_board::ToolTaskBoardMoveCard::new()),
        Box::new(crate::tools::tool_task_board::ToolTaskBoardDeleteCard::new()),
        Box::new(crate::tools::tool_task_board::ToolTaskReadyCards::new()),
        Box::new(crate::tools::tool_task_board::ToolTaskBoardClaimCard::new()),
        Box::new(crate::tools::tool_task_board::ToolTaskBoardDiscover::new()),
        Box::new(crate::tools::tool_task_board_authority::ToolTaskBoardAuthority::new()),
        Box::new(crate::tools::tool_task_batch::ToolBoardCreateBatch::new()),
        Box::new(crate::tools::tool_task_agent::ToolTaskAgentUpdate::new()),
        Box::new(crate::tools::tool_task_agent::ToolTaskAgentComplete::new()),
        Box::new(crate::tools::tool_task_agent::ToolTaskAgentFail::new()),
        Box::new(crate::tools::tool_task_agent::ToolTaskAssignAgent::new()),
        Box::new(crate::tools::tool_task_spawn_agent::ToolTaskSpawnAgent::new()),
        Box::new(crate::tools::tool_spawn_ab::ToolSpawnAb::new()),
        Box::new(crate::tools::tool_spawn_ab::ToolPickAbWinner::new()),
        Box::new(crate::tools::tool_task_batch::ToolSpawnAgentsBatch::new()),
        Box::new(crate::tools::tool_task_check_agents::ToolTaskCheckAgents::new()),
        Box::new(crate::tools::tool_task_overview::ToolTaskOverview::new()),
        Box::new(crate::tools::tool_agent_diff::ToolAgentDiff::new()),
        Box::new(crate::tools::tool_agent_pulse::ToolAgentPulse::new()),
        Box::new(crate::tools::tool_agent_chat_summary::ToolAgentChatSummary::new()),
        Box::new(crate::tools::tool_agent_steer::ToolAgentSteer::new()),
        Box::new(crate::tools::tool_agent_planner_qna::ToolAgentAskPlanner::new()),
        Box::new(crate::tools::tool_agent_planner_qna::ToolPlannerReply::new()),
        Box::new(crate::tools::tool_agent_planner_qna::ToolTaskQuestionsList::new()),
        Box::new(crate::tools::tool_card_comment::ToolCardCommentAdd::new()),
        Box::new(crate::tools::tool_card_comment::ToolCardCommentList::new()),
        Box::new(crate::tools::tool_task_broadcast::ToolTaskBroadcast::new()),
        Box::new(crate::tools::tool_agent_lifecycle::ToolCancelAgent::new()),
        Box::new(crate::tools::tool_task_agent_finish::ToolTaskAgentFinish::new()),
        Box::new(crate::tools::tool_task_mark_card::ToolTaskMarkCardDone::new()),
        Box::new(crate::tools::tool_task_mark_card::ToolTaskMarkCardFailed::new()),
        Box::new(crate::tools::tool_task_mark_card::ToolTaskFinalizeCard::new()),
        Box::new(crate::tools::tool_task_batch::ToolMarkDoneBatch::new()),
        Box::new(crate::tools::tool_task_batch::ToolMarkFailedBatch::new()),
        Box::new(crate::tools::tool_task_merge_agent::ToolTaskMergeAgent::new()),
        Box::new(crate::tools::tool_task_batch::ToolMergeReadyInOrder::new()),
        Box::new(crate::tools::tool_task_restart_agent::ToolTaskRestartAgent::new()),
        Box::new(crate::tools::tool_task_verify_card::ToolTaskVerifyCard::new()),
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
        Box::new(crate::tools::tool_organization::ToolOrganization {
            name: "organization_list".into(),
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_organization::ToolOrganization {
            name: "organization_candidates".into(),
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_organization::ToolOrganization {
            name: "organization_apply".into(),
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_organization::ToolOrganization {
            name: "organization_status".into(),
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_work_inspect::ToolWorkInspect {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_metrics::ToolMetrics {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_causal_trace::ToolCausalTrace {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_disagreement::ToolDisagreementFile {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_disagreement::ToolDisagreementList {
            config_path: config_path.clone(),
        }),
        Box::new(
            crate::tools::tool_disagreement::ToolDisagreementAdjudicate {
                config_path: config_path.clone(),
            },
        ),
        Box::new(crate::tools::tool_fact_ledger::ToolClaimRecord {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_fact_ledger::ToolClaimList {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_agent_interact::ToolAgentsOverview {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_agent_interact::ToolAgentMessage {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_agent_interact::ToolAgentPeerGrant {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_team::ToolTeamSeat {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_team::ToolTeamRoleGrant {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_agent_interact::ToolProgressReport {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_agent_interact::ToolAgentMailbox {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_background_agents::ToolAgentList {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_background_agents::ToolAgentStatus {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_background_agents::ToolAgentResult {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_background_agents::ToolAgentLifecycle {
            config_path: config_path.clone(),
        }),
        Box::new(crate::tools::tool_background_agents::ToolAgentCancel {
            config_path: config_path.clone(),
        }),
    ];

    let worktree_tools: Vec<Box<dyn Tool + Send>> = vec![
        Box::new(crate::tools::tool_worktree_create::ToolWorktreeCreate),
        Box::new(crate::tools::tool_worktree_merge::ToolWorktreeMerge::new()),
    ];

    let review_tools: Vec<Box<dyn Tool + Send>> = super::tool_review::ReviewToolKind::ALL
        .into_iter()
        .map(|kind| Box::new(super::tool_review::ToolReview(kind)) as Box<dyn Tool + Send>)
        .collect();

    let collaboration_tools: Vec<Box<dyn Tool + Send>> =
        crate::tools::tool_collaboration::CollaborationTool::ALL
            .into_iter()
            .map(|kind| {
                Box::new(crate::tools::tool_collaboration::ToolCollaboration {
                    kind,
                    config_path: config_path.clone(),
                }) as Box<dyn Tool + Send>
            })
            .collect();

    vec![
        ToolGroup {
            name: "Apps".into(),
            description: "App authoring, state, bindings and supervised viewers".into(),
            category: ToolGroupCategory::Builtin,
            tools: [
                crate::tools::tool_app::Family::App,
                crate::tools::tool_app::Family::Build,
                crate::tools::tool_app::Family::State,
                crate::tools::tool_app::Family::Binding,
                crate::tools::tool_app::Family::Layout,
                crate::tools::tool_app::Family::View,
                crate::tools::tool_app::Family::Source,
                crate::tools::tool_app::Family::Event,
                crate::tools::tool_app::Family::Inspect,
                crate::tools::tool_app::Family::Screenshot,
            ]
            .into_iter()
            .map(|family| {
                Box::new(crate::tools::tool_app::ToolApp {
                    config_path: config_path.clone(),
                    family,
                }) as Box<dyn Tool + Send>
            })
            .collect(),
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
            tools: collaboration_tools,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The System group at 19da55039, before the builtin tools moved to this crate, in order.
    const SYSTEM: &[&str] = &[
        "manage_mcp",
        "python",
        "shell",
        "process_start",
        "process_list",
        "process_read",
        "process_kill",
        "clean_background_processes",
        "process_subscribe",
        "process_write_stdin",
        "shell_service",
        "tool_job",
        "wait",
        "schedule",
        "pause",
        "resume",
        "add_workspace_folder",
    ];

    /// Every builtin group at 19da55039, plus the Collaboration group added since: name,
    /// description, category and tool names in order.
    const GROUPS: &[(&str, &str, &str, &[&str])] = &[
        (
            "Apps",
            "App authoring, state, bindings and supervised viewers",
            "builtin",
            &[
                "app",
                "app_build",
                "app_state",
                "app_binding",
                "app_layout",
                "app_view",
                "app_source",
                "app_event",
                "app_inspect",
                "app_screenshot",
            ],
        ),
        (
            "Codebase Search",
            "Codebase search tools",
            "builtin",
            &[
                "search_symbol_definition",
                "tree",
                "cat",
                "search_pattern",
                "glob",
                "codegraph_overview",
                "code_health",
                "git_risk",
                "code_why",
                "code_duplication",
                "dead_code",
                "security_scan",
                "pr_blast",
                "code_map",
                "design_system",
            ],
        ),
        (
            "Codebase Change",
            "Codebase modification tools",
            "builtin",
            &[
                "create_textdoc",
                "update_textdoc",
                "update_textdoc_by_lines",
                "update_textdoc_regex",
                "update_textdoc_anchored",
                "apply_patch",
                "undo_textdoc",
                "rm",
                "mv",
            ],
        ),
        (
            "Web",
            "Web tools",
            "builtin",
            &[
                "web",
                "web_search",
                "chrome",
                "ui_probe",
                "mark_elements",
                "contrast_audit",
                "image_region",
                "visual_diff",
            ],
        ),
        (
            "System",
            "System tools",
            "builtin",
            &[
                "manage_mcp",
                "python",
                "shell",
                "process_start",
                "process_list",
                "process_read",
                "process_kill",
                "clean_background_processes",
                "process_subscribe",
                "process_write_stdin",
                "shell_service",
                "tool_job",
                "wait",
                "schedule",
                "pause",
                "resume",
                "add_workspace_folder",
            ],
        ),
        (
            "Strategic Planning",
            "Strategic planning tools",
            "builtin",
            &["subagent"],
        ),
        (
            "Knowledge",
            "Knowledge tools",
            "builtin",
            &[
                "activate_skill",
                "knowledge",
                "create_knowledge",
                "get_trajectory_context",
                "search_trajectories",
            ],
        ),
        (
            "Interaction",
            "User interaction tools",
            "builtin",
            &[
                "ask_questions",
                "buddy_say",
                "buddy_render_controls",
                "buddy_get_logs",
                "buddy_get_internal_context",
                "buddy_create_issue",
                "buddy_open_view",
                "buddy_open_setup_flow",
                "buddy_create_draft",
                "buddy_launch_investigation",
                "buddy_log_activity",
                "buddy_speak",
                "buddy_runtime_event",
                "buddy_memory_search",
                "buddy_memory_create",
                "buddy_memory_archive",
                "buddy_memory_retag",
                "buddy_memory_merge",
                "buddy_user_pref_list",
                "buddy_user_pref_upsert",
                "buddy_user_pref_remove",
                "refact_engine_clone",
                "refact_engine_search",
                "refact_engine_cat",
                "buddy_open_issue",
            ],
        ),
        (
            "Chat Management",
            "Chat compression and handoff tools",
            "builtin",
            &[
                "set_trajectory_label",
                "get_goal",
                "set_goal",
                "update_goal",
                "validate_goal",
            ],
        ),
        (
            "Task Management",
            "Task workspace and kanban board tools",
            "builtin",
            &[
                "task_start",
                "board_get",
                "board_create",
                "board_update",
                "board_move",
                "board_delete",
                "ready_cards",
                "board_claim",
                "board_discover",
                "task_board_authority",
                "board_create_batch",
                "agent_update",
                "agent_complete",
                "agent_fail",
                "assign_agent",
                "spawn_agent",
                "spawn_ab",
                "pick_ab_winner",
                "spawn_agents_batch",
                "check_agents",
                "task_overview",
                "agent_diff",
                "agent_pulse",
                "agent_chat_summary",
                "agent_steer",
                "agent_ask_planner",
                "planner_reply",
                "task_questions_list",
                "card_comment_add",
                "card_comment_list",
                "task_broadcast",
                "cancel_agent",
                "agent_finish",
                "mark_done",
                "mark_failed",
                "finalize_card",
                "mark_done_batch",
                "mark_failed_batch",
                "merge_agent",
                "merge_ready_in_order",
                "restart_agent",
                "task_verify_card",
                "doc_list",
                "doc_get",
                "doc_create",
                "doc_update",
                "doc_append",
                "doc_delete",
                "doc_pin",
                "doc_history",
                "task_mem_save",
                "task_mem_get",
                "task_mem_search",
                "task_mem_pin",
                "task_mem_archive",
                "task_mem_unarchive",
                "task_mem_inbox",
                "task_mem_triage_done",
            ],
        ),
        (
            "Background Agents",
            "Inspect and control background agents spawned by chats",
            "builtin",
            &[
                "agent_approval",
                "work_overview",
                "organization_list",
                "organization_candidates",
                "organization_apply",
                "organization_status",
                "work_inspect",
                "metrics",
                "causal_trace",
                "disagreement_file",
                "disagreement_list",
                "disagreement_adjudicate",
                "claim_record",
                "claim_list",
                "agents_overview",
                "agent_message",
                "agent_peer_grant",
                "team_seat",
                "team_role_grant",
                "progress_report",
                "agent_mailbox",
                "agent_list",
                "agent_status",
                "agent_result",
                "agent_lifecycle",
                "agent_cancel",
            ],
        ),
        (
            "Worktrees",
            "Worktree lifecycle tools",
            "builtin",
            &["worktree_create", "worktree_merge"],
        ),
        (
            "Review",
            "Durable chat-led review context, annotations, and discussions",
            "builtin",
            &[
                "review_open",
                "review_read",
                "review_tour",
                "review_finding",
                "review_source",
                "review_reply",
                "review_import_comments",
                "review_outbox",
                "review_prepare_execution",
                "review_record_evidence",
            ],
        ),
        (
            "Collaboration",
            "Threads, reactions and decisions of the current chat",
            "builtin",
            &[
                "list_threads",
                "read_thread",
                "add_reaction",
                "remove_reaction",
                "list_decisions",
                "read_decision",
                "propose_decision",
            ],
        ),
    ];

    /// The tools whose availability depends on a capability (`Tool::tool_depends_on`) at 19da55039.
    const DEPENDS_ON: &[(&str, &[&str])] = &[
        ("search_symbol_definition", &["codegraph"]),
        ("codegraph_overview", &["codegraph"]),
        ("code_health", &["codegraph"]),
        ("git_risk", &["codegraph"]),
        ("code_why", &["codegraph"]),
        ("code_duplication", &["codegraph"]),
        ("dead_code", &["codegraph"]),
        ("security_scan", &["codegraph"]),
        ("pr_blast", &["codegraph"]),
        ("code_map", &["codegraph"]),
        ("knowledge", &["knowledge"]),
        ("create_knowledge", &["knowledge"]),
    ];

    /// The tools that report a config path (`Tool::has_config_path`) at 19da55039, in catalog order.
    const HAS_CONFIG_PATH: &[&str] = &[
        "app",
        "app_build",
        "app_state",
        "app_binding",
        "app_layout",
        "app_view",
        "app_source",
        "app_event",
        "app_inspect",
        "app_screenshot",
        "design_system",
        "chrome",
        "ui_probe",
        "mark_elements",
        "contrast_audit",
        "image_region",
        "visual_diff",
        "shell",
        "process_start",
        "process_list",
        "process_read",
        "process_kill",
        "clean_background_processes",
        "process_subscribe",
        "process_write_stdin",
        "shell_service",
        "tool_job",
        "wait",
        "schedule",
    ];

    /// Core's unit tests build the catalog from `refact_lsp::wiring::tools::core_test_tools`, a
    /// hand-kept mirror of this factory in which the tools that live in this crate only report what
    /// `src/wiring/core_test_tool_descriptors.json` records for them. The mirror's complete output
    /// must be the installed factory's: the same System tools and groups in the same order, and for
    /// every tool the same descriptor, dependencies, confirmation rules and configuration, with and
    /// without a configuration file. After changing a tool that lives here, refresh the file by
    /// running this test with `REFACT_UPDATE_CORE_TOOL_DESCRIPTORS=1`; after adding, removing or
    /// reordering a builtin tool, change the mirror the same way.
    #[test]
    fn core_test_mirror_matches_the_installed_factory() {
        use refact_lsp::wiring::tools::core_test_tools;
        const FIXTURE: &str = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../src/wiring/core_test_tool_descriptors.json"
        );
        crate::install();
        let installed = refact_lsp::wiring::tools::provider().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let located = configuration_overriding_every_tool(dir.path(), installed);
        let described = core_test_tools::descriptor_only_names();

        if std::env::var_os("REFACT_UPDATE_CORE_TOOL_DESCRIPTORS").is_some() {
            let plain = all_tools(installed, "");
            let with_path = all_tools(installed, &located);
            let mut recorded = serde_json::Map::new();
            for name in &described {
                let index = plain
                    .iter()
                    .position(|tool| tool.tool_description().name == *name)
                    .unwrap_or_else(|| {
                        panic!("the mirror describes {name}, which the factory lacks")
                    });
                let (tool, located_tool) = (&plain[index], &with_path[index]);
                let desc = located_tool.tool_description();
                let config = located_tool.config();
                let from_file = refact_lsp::tools::tools_description::tool_config_from_yaml(
                    &desc.source.config_path,
                    &desc.name,
                );
                let ignores_file = format!("{config:?}") != format!("{from_file:?}");
                recorded.insert(
                    name.to_string(),
                    serde_json::json!({
                        "desc": tool.tool_description(),
                        "uses_config_path": desc.source.config_path == located,
                        "has_config_path": tool.has_config_path().is_some(),
                        "depends_on": tool.tool_depends_on(),
                        "confirm_deny_rules": tool.confirm_deny_rules(),
                        "config": ignores_file.then(|| config.unwrap()),
                    }),
                );
            }
            let rendered = serde_json::to_string_pretty(&recorded).unwrap() + "\n";
            std::fs::write(FIXTURE, rendered).unwrap();
            return;
        }

        let text = std::fs::read_to_string(FIXTURE).unwrap();
        let fixture: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&text).unwrap();
        let mut recorded: Vec<&str> = fixture.keys().map(String::as_str).collect();
        recorded.sort_unstable();
        let mut expected = described.clone();
        expected.sort_unstable();
        assert_eq!(
            recorded, expected,
            "core_test_tool_descriptors.json must record exactly the tools the mirror describes; \
             rerun with REFACT_UPDATE_CORE_TOOL_DESCRIPTORS=1"
        );
        for config_path in ["", located.as_str()] {
            let mirror = catalog_snapshot(&core_test_tools::CoreTestTools, config_path);
            let factory = catalog_snapshot(installed, config_path);
            if mirror != factory {
                let difference = first_difference("catalog", &mirror, &factory)
                    .unwrap_or_else(|| "an unlocated difference".to_string());
                panic!(
                    "core's test mirror differs from the installed factory (config path \
                     {config_path:?}) at {difference}; update refact_lsp::wiring::tools::\
                     core_test_tools, or rerun with REFACT_UPDATE_CORE_TOOL_DESCRIPTORS=1"
                );
            }
        }
    }

    fn all_tools(
        provider: &dyn refact_lsp::wiring::tools::BuiltinToolProvider,
        config_path: &str,
    ) -> Vec<Box<dyn Tool + Send>> {
        provider
            .builtin_tool_groups(config_path.to_string())
            .into_iter()
            .flat_map(|group| group.tools)
            .collect()
    }

    /// A configuration file that disables every builtin tool and allows it to run in parallel, the
    /// opposite of the defaults, so a tool that ignores its file shows.
    fn configuration_overriding_every_tool(
        dir: &std::path::Path,
        provider: &dyn refact_lsp::wiring::tools::BuiltinToolProvider,
    ) -> String {
        let overrides: serde_json::Map<String, serde_json::Value> = all_tools(provider, "")
            .iter()
            .map(|tool| {
                let config = serde_json::json!({"enabled": false, "allow_parallel": true});
                (tool.tool_description().name, config)
            })
            .collect();
        let path = dir.join("builtin_tools.yaml");
        let yaml = serde_yaml::to_string(&serde_json::json!({"tools": overrides})).unwrap();
        std::fs::write(&path, yaml).unwrap();
        path.to_str().unwrap().to_string()
    }

    /// Everything the catalog reads from a builtin tool provider, in order.
    fn catalog_snapshot(
        provider: &dyn refact_lsp::wiring::tools::BuiltinToolProvider,
        config_path: &str,
    ) -> serde_json::Value {
        let tool = |tool: &Box<dyn Tool + Send>| {
            serde_json::json!({
                "desc": tool.tool_description(),
                "has_config_path": tool.has_config_path(),
                "depends_on": tool.tool_depends_on(),
                "confirm_deny_rules": tool.confirm_deny_rules(),
                "config": match tool.config() {
                    Ok(config) => serde_json::json!({"ok": config}),
                    Err(error) => serde_json::json!({"error": error}),
                },
            })
        };
        let groups: Vec<serde_json::Value> = provider
            .builtin_tool_groups(config_path.to_string())
            .iter()
            .map(|group| {
                serde_json::json!({
                    "name": group.name,
                    "description": group.description,
                    "category": group.category,
                    "tools": group.tools.iter().map(tool).collect::<Vec<_>>(),
                })
            })
            .collect();
        let system: Vec<serde_json::Value> = provider
            .system_tools(config_path.to_string())
            .iter()
            .map(tool)
            .collect();
        let mut snapshot = serde_json::json!({"system_tools": system, "groups": groups});
        normalize_today(&mut snapshot);
        snapshot
    }

    /// Descriptions such as web_search's embed the current UTC date ("Today is 2026-12-08."); the
    /// recorded mirror keeps the date it was generated on, so compare both with the date masked.
    fn normalize_today(value: &mut serde_json::Value) {
        const MARKER: &str = "Today is ";
        match value {
            serde_json::Value::String(text) => {
                let mut out = String::with_capacity(text.len());
                let mut rest = text.as_str();
                while let Some(at) = rest.find(MARKER) {
                    let (before, after) = rest.split_at(at + MARKER.len());
                    out.push_str(before);
                    let date = after.as_bytes().get(..10);
                    let is_date = date.is_some_and(|d| {
                        d.iter().enumerate().all(|(i, b)| match i {
                            4 | 7 => *b == b'-',
                            _ => b.is_ascii_digit(),
                        })
                    });
                    if is_date {
                        out.push_str("<today>");
                        rest = &after[10..];
                    } else {
                        rest = after;
                    }
                }
                out.push_str(rest);
                *text = out;
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(normalize_today),
            serde_json::Value::Object(fields) => fields.values_mut().for_each(normalize_today),
            _ => {}
        }
    }

    /// Where two snapshots first differ, with both sides, or `None` when they are equal.
    fn first_difference(
        path: &str,
        mirror: &serde_json::Value,
        factory: &serde_json::Value,
    ) -> Option<String> {
        use serde_json::Value;
        let shown = |value: &Value| value.to_string().chars().take(400).collect::<String>();
        match (mirror, factory) {
            (Value::Array(left), Value::Array(right)) => {
                let entries = left.iter().zip(right).enumerate();
                let differing = entries.into_iter().find_map(|(index, (left, right))| {
                    let name = right
                        .get("name")
                        .or_else(|| right.pointer("/desc/name"))
                        .and_then(Value::as_str);
                    let entry = match name {
                        Some(name) => format!("{path}[{index}: {name}]"),
                        None => format!("{path}[{index}]"),
                    };
                    first_difference(&entry, left, right)
                });
                differing.or_else(|| {
                    (left.len() != right.len()).then(|| {
                        format!(
                            "{path}: the mirror has {} entries, the factory {}",
                            left.len(),
                            right.len()
                        )
                    })
                })
            }
            (Value::Object(left), Value::Object(right)) => {
                let keys: std::collections::BTreeSet<&String> =
                    left.keys().chain(right.keys()).collect();
                keys.into_iter()
                    .find_map(|key| match (left.get(key), right.get(key)) {
                        (Some(left), Some(right)) => {
                            first_difference(&format!("{path}.{key}"), left, right)
                        }
                        (Some(left), None) => Some(format!(
                            "{path}.{key}: only the mirror has it ({})",
                            shown(left)
                        )),
                        (None, Some(right)) => Some(format!(
                            "{path}.{key}: only the factory has it ({})",
                            shown(right)
                        )),
                        (None, None) => None,
                    })
            }
            _ => (mirror != factory).then(|| {
                format!(
                    "{path}: the mirror has {}, the factory {}",
                    shown(mirror),
                    shown(factory)
                )
            }),
        }
    }

    #[test]
    fn catalog_dates_are_masked_but_other_text_is_not() {
        let mut value = serde_json::json!({
            "a": "Search. Today is 2026-12-08. Cite URLs.",
            "b": ["Today is 2027-01-31.", "Today is soon"],
            "c": "Today is 2026-1-8."
        });
        normalize_today(&mut value);
        assert_eq!(
            value,
            serde_json::json!({
                "a": "Search. Today is <today>. Cite URLs.",
                "b": ["Today is <today>.", "Today is soon"],
                "c": "Today is 2026-1-8."
            })
        );
    }

    #[test]
    fn first_difference_reports_keys_present_on_one_side() {
        let mirror = serde_json::json!({"desc": {"name": "t", "default": null}});
        let factory = serde_json::json!({"desc": {"name": "t"}});
        let difference =
            first_difference("catalog", &mirror, &factory).expect("absent vs null differs");
        assert!(
            difference.contains("catalog.desc.default: only the mirror has it"),
            "{difference}"
        );
        let difference =
            first_difference("catalog", &factory, &mirror).expect("null vs absent differs");
        assert!(
            difference.contains("only the factory has it"),
            "{difference}"
        );
        assert_eq!(first_difference("catalog", &mirror, &mirror), None);
    }

    fn names(tools: &[Box<dyn Tool + Send>]) -> Vec<String> {
        tools
            .iter()
            .map(|tool| tool.tool_description().name)
            .collect()
    }

    /// The installed catalog is the one core built before the tools moved to this crate: the same
    /// tools, in the same groups and order, with the same availability inputs. The factory builds
    /// every tool unconditionally, so this covers every mode; modes and availability filter it in
    /// core, unchanged.
    #[test]
    fn installed_builtin_catalog_matches_the_pre_split_catalog() {
        crate::install();
        let provider =
            refact_lsp::wiring::tools::provider().expect("install() registers the builtin tools");
        assert!(refact_lsp::wiring::tools::require_installed().is_ok());
        for config_path in ["", "/tmp/split-snapshot/builtin_tools.yaml"] {
            assert_eq!(
                names(&provider.system_tools(config_path.to_string())),
                SYSTEM,
                "{config_path}"
            );
            let groups = provider.builtin_tool_groups(config_path.to_string());
            let actual: Vec<(String, String, String, Vec<String>)> = groups
                .iter()
                .map(|group| {
                    (
                        group.name.clone(),
                        group.description.clone(),
                        serde_json::to_value(group.category)
                            .unwrap()
                            .as_str()
                            .unwrap()
                            .to_string(),
                        names(&group.tools),
                    )
                })
                .collect();
            let expected: Vec<(String, String, String, Vec<String>)> = GROUPS
                .iter()
                .map(|(name, description, category, tools)| {
                    (
                        name.to_string(),
                        description.to_string(),
                        category.to_string(),
                        tools.iter().map(|tool| tool.to_string()).collect(),
                    )
                })
                .collect();
            assert_eq!(actual, expected, "{config_path}");
            let tools: Vec<&Box<dyn Tool + Send>> =
                groups.iter().flat_map(|group| &group.tools).collect();
            let depends_on: Vec<(String, Vec<String>)> = tools
                .iter()
                .filter(|tool| !tool.tool_depends_on().is_empty())
                .map(|tool| (tool.tool_description().name, tool.tool_depends_on()))
                .collect();
            let expected_depends_on: Vec<(String, Vec<String>)> = DEPENDS_ON
                .iter()
                .map(|(name, needs)| {
                    (
                        name.to_string(),
                        needs.iter().map(|need| need.to_string()).collect(),
                    )
                })
                .collect();
            assert_eq!(depends_on, expected_depends_on, "{config_path}");
            let mut with_config_path: Vec<String> = Vec::new();
            for tool in &tools {
                let name = tool.tool_description().name;
                if tool.has_config_path().is_some() && !with_config_path.contains(&name) {
                    with_config_path.push(name);
                }
            }
            assert_eq!(with_config_path, HAS_CONFIG_PATH, "{config_path}");
        }
    }
}
