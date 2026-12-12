import type {
  ChatContextFile,
  ToolCall,
  ToolMessage,
} from "../../services/refact";
import { AgenticTool, isAgenticToolName } from "../Tools/AgenticTool";
import { AgentStatusView } from "./AgentStatusView";
import { AgentPulseView } from "./AgentPulseView";
import { AgentDiffView } from "./AgentDiffView";
import { TaskDocumentsView } from "./TaskDocumentsView";
import { SearchTool } from "./ToolCard/SearchTool";
import { KnowledgeTool } from "./ToolCard/KnowledgeTool";
import { WebTool } from "./ToolCard/WebTool";

export const PYTHON_NATIVE_RESULT_TOOLS: ReadonlySet<string> = new Set([
  "subagent",
  "agent_message",
  "agent_list",
  "agents_overview",
  "agent_status",
  "agent_result",
  "agent_approval",
  "agent_lifecycle",
  "agent_mailbox",
  "agent_peer_grant",
  "agent_cancel",
  "team_seat",
  "team_role_grant",
  "spawn_agent",
  "spawn_ab",
  "spawn_agents_batch",
  "check_agents",
  "wait_agents",
  "restart_agent",
  "resume_agent",
  "pause_agent",
  "cancel_agent",
  "assign_agent",
  "merge_agent",
  "merge_ready_in_order",
  "pick_ab_winner",
  "task_broadcast",
  "agent_steer",
  "agent_ask_planner",
  "planner_reply",
  "agent_update",
  "agent_complete",
  "agent_fail",
  "agent_chat_summary",
  "task_overview",
  "task_questions_list",
  "task_start",
  "task_verify_card",
  "board_get",
  "board_create",
  "board_create_batch",
  "board_update",
  "board_move",
  "board_delete",
  "ready_cards",
  "board_claim",
  "board_discover",
  "finalize_card",
  "task_board_authority",
  "mark_done",
  "mark_done_batch",
  "mark_failed",
  "mark_failed_batch",
  "doc_create",
  "doc_update",
  "doc_append",
  "doc_delete",
  "doc_pin",
  "doc_history",
  "task_mem_save",
  "task_mem_get",
  "task_mem_search",
  "task_mem_inbox",
  "task_mem_pin",
  "task_mem_archive",
  "task_mem_unarchive",
  "task_mem_triage_done",
  "agent_pulse",
  "agent_diff",
  "doc_list",
  "doc_get",
  "knowledge",
  "create_knowledge",
  "search_trajectories",
  "get_trajectory_context",
  "search_pattern",
  "search_symbol_definition",
  "glob",
  "web_search",
  "web",
]);

export function renderDedicatedToolCard({
  toolCall,
  index,
  contextFiles,
  suppliedResult,
  dialogInPreview,
  threadId,
}: {
  toolCall: ToolCall;
  index: number;
  contextFiles?: ChatContextFile[];
  suppliedResult?: ToolMessage;
  dialogInPreview?: boolean;
  threadId?: string;
}) {
  const headName = toolCall.function.name;
  if (headName === "search_pattern") {
    return (
      <SearchTool
        key={`search-pattern-tool-${index}`}
        toolCall={toolCall}
        suppliedResult={suppliedResult}
        toolType="search_pattern"
        contextFiles={contextFiles}
      />
    );
  }

  if (headName === "search_symbol_definition") {
    return (
      <SearchTool
        key={`search-symbol-tool-${index}`}
        toolCall={toolCall}
        suppliedResult={suppliedResult}
        toolType="search_symbol_definition"
        contextFiles={contextFiles}
      />
    );
  }

  if (headName === "glob") {
    return (
      <SearchTool
        key={`glob-tool-${index}`}
        toolCall={toolCall}
        suppliedResult={suppliedResult}
        toolType="glob"
        contextFiles={contextFiles}
      />
    );
  }

  if (headName === "knowledge") {
    return (
      <KnowledgeTool
        key={`knowledge-tool-${index}`}
        toolCall={toolCall}
        suppliedResult={suppliedResult}
        toolType="knowledge"
        contextFiles={contextFiles}
      />
    );
  }

  if (headName === "search_trajectories") {
    return (
      <KnowledgeTool
        key={`trajectories-tool-${index}`}
        toolCall={toolCall}
        suppliedResult={suppliedResult}
        toolType="search_trajectories"
        contextFiles={contextFiles}
      />
    );
  }

  if (headName === "get_trajectory_context") {
    return (
      <KnowledgeTool
        key={`trajectory-context-tool-${index}`}
        toolCall={toolCall}
        suppliedResult={suppliedResult}
        toolType="trajectories"
        contextFiles={contextFiles}
      />
    );
  }

  if (headName === "create_knowledge") {
    return (
      <KnowledgeTool
        key={`create-knowledge-tool-${index}`}
        toolCall={toolCall}
        suppliedResult={suppliedResult}
        toolType="create_knowledge"
        contextFiles={contextFiles}
      />
    );
  }

  if (headName === "web") {
    return (
      <WebTool
        key={`web-tool-${index}`}
        toolCall={toolCall}
        suppliedResult={suppliedResult}
        toolType="web"
        contextFiles={contextFiles}
      />
    );
  }

  if (headName === "web_search") {
    return (
      <WebTool
        key={`web-search-tool-${index}`}
        toolCall={toolCall}
        suppliedResult={suppliedResult}
        toolType="web_search"
        contextFiles={contextFiles}
      />
    );
  }

  if (headName === "check_agents") {
    return (
      <AgentStatusView
        key={`agent-status-tool-${toolCall.id ?? index}`}
        dialogInPreview={dialogInPreview}
        toolCall={toolCall}
        suppliedResult={suppliedResult}
      />
    );
  }

  if (headName === "agent_pulse") {
    return (
      <AgentPulseView
        key={`agent-pulse-tool-${toolCall.id ?? index}`}
        toolCall={toolCall}
        suppliedResult={suppliedResult}
      />
    );
  }

  if (headName === "agent_diff") {
    return (
      <AgentDiffView
        key={`agent-diff-tool-${toolCall.id ?? index}`}
        toolCall={toolCall}
        suppliedResult={suppliedResult}
      />
    );
  }

  if (headName === "doc_list" || headName === "doc_get") {
    return (
      <TaskDocumentsView
        key={`task-documents-tool-${toolCall.id ?? index}`}
        toolCall={toolCall}
        suppliedResult={suppliedResult}
        toolType={headName}
      />
    );
  }

  if (isAgenticToolName(headName)) {
    return (
      <AgenticTool
        key={`agentic-tool-${headName}-${toolCall.id ?? index}`}
        toolCall={toolCall}
        suppliedResult={suppliedResult}
        dialogInPreview={dialogInPreview}
        threadId={threadId}
      />
    );
  }
  return null;
}
