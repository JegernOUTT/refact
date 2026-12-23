import type {
  PythonCallRecord,
  PythonApprovalRequest,
  PythonDisplay,
} from "../../../services/refact/types";
import { ToolConfirmationPauseReason, Usage } from "../../../services/refact";
import { SystemPrompts } from "../../../services/refact/prompts";
import type {
  BoardInterruption,
  CodeModeStatus,
  CompressionPhase,
  CompressionReason,
  ReviewReadiness,
  TurnProgress,
} from "../../../services/refact/chatSubscription";
import {
  BackgroundAgentSummary,
  ChatMessages,
  GoalSnapshot,
  PendingQuestionSet,
} from "../../../services/refact/types";
import type { WorktreeMeta } from "../../../services/refact/worktrees";
import { parseOrElse } from "../../../utils/parseOrElse";
import { BuddyThreadMeta } from "../../Buddy/types";

export type PythonRunState = {
  run_id: string;
  status: "running" | "background" | "finished";
  finalStatus?: string;
  background: boolean;
  started_at_ms: number;
  calls: PythonCallRecord[];
  stdout: string;
  /** Displays the script showed so far, in index order. */
  displays?: PythonDisplay[];
};

export type ImageFile = {
  name: string;
  content: string | ArrayBuffer | null;
  type: string;
};

export type TextFile = {
  name: string;
  content: string;
};

export type ToolConfirmationStatus = {
  wasInteracted: boolean;
  confirmationStatus: boolean;
};

// Task Progress Widget types
export type TodoStatus = "pending" | "in_progress" | "completed" | "failed";

export type TodoItem = {
  id: string;
  content: string;
  status: TodoStatus;
};

import type {
  PushMode,
  QueuedEvent,
  QueuedItem,
} from "../../../services/refact/chatSubscription";

export type { PushMode, QueuedEvent, QueuedItem };

/** A single item returned by the wand-preview endpoint, shown as an editable chip. */
export type ManualPreviewItem = {
  /** "memory" | "trajectory" | "file" */
  kind: "memory" | "trajectory" | "file";
  /** Human-friendly display label for the chip */
  label: string;
  /** Full ContextFile to inject when the user sends */
  context_file: {
    file_name: string;
    file_content: string;
    line1: number;
    line2: number;
    usefulness: number;
    skip_pp?: boolean;
    gradient_type?: number;
  };
};

export type IntegrationMeta = {
  name?: string;
  path?: string;
  project?: string;
  shouldIntermediatePageShowUp?: boolean;
};

const REASONING_EFFORTS = [
  "none",
  "minimal",
  "low",
  "medium",
  "high",
  "xhigh",
  "max",
  "persistent",
  "ultra",
] as const;

export type ReasoningEffort = (typeof REASONING_EFFORTS)[number];

export function isReasoningEffort(v: unknown): v is ReasoningEffort {
  return REASONING_EFFORTS.some((level) => level === v);
}

// These are explicit, per-chat choices, not levels to inherit or rank above max.
export function isChatOnlyEffort(v: unknown): v is "persistent" | "ultra" {
  return v === "persistent" || v === "ultra";
}

// Use the same atomic patch for the optimistic thread, draft and live request.
export function chatModelPatch(
  previous: Pick<ChatThread, "model" | "reasoning_effort"> | null,
  model: string,
) {
  return previous?.model !== model &&
    isChatOnlyEffort(previous?.reasoning_effort)
    ? { model, reasoning_effort: null }
    : { model };
}

export type ChatThread = {
  app_workspace_raw?: unknown;
  app_workspace?: import("../../Apps/appWorkspace").AppWorkspace | null;
  recovery_policy?:
    | import("../../../services/refact/chatSubscription").RecoveryPolicyOverrides
    | null;
  id: string;
  messages: ChatMessages;
  model: string;
  title?: string;
  createdAt?: string;
  updatedAt?: string;
  tool_use?: ToolUse;
  isTitleGenerated?: boolean;
  boost_reasoning?: boolean;
  /** Explicit reasoning effort or chat-only mode. null = use backend default. */
  reasoning_effort?: ReasoningEffort | null;
  /** Thinking budget in tokens (for Anthropic, Qwen, Gemini 2.5). null = use backend default */
  thinking_budget?: number | null;
  /** Temperature for sampling (0-2). null = use backend default */
  temperature?: number | null;
  /** Frequency penalty for sampling (-2 to 2). null = use backend default */
  frequency_penalty?: number | null;
  /** Maximum tokens for response. null = use backend default */
  max_tokens?: number | null;
  top_p?: number | null;
  generation_baseline?:
    | import("../../../services/refact/chatCommands").EffectiveGenerationSettings
    | null;
  auto_compression_cap?: number | null;
  /** Whether to allow parallel tool calls. null = use backend default */
  parallel_tool_calls?: boolean | null;
  integration?: IntegrationMeta | null;
  mode?: ChatModeId;
  project_name?: string;
  last_user_message_id?: string;
  new_chat_suggested: SuggestedChat;
  auto_approve_editing_tools?: boolean;
  auto_approve_dangerous_commands?: boolean;
  modelMaximumContextTokens?: number;
  currentMaximumContextTokens?: number;
  currentMessageContextTokens?: number;
  increase_max_tokens?: boolean;
  include_project_info?: boolean;
  context_tokens_cap?: number;
  /** If true, this chat belongs to a task workspace and should not appear in regular chat tabs */
  is_task_chat?: boolean;
  /** Task metadata for task-related chats */
  task_meta?: {
    task_id: string;
    role: string;
    agent_id?: string;
    card_id?: string;
    planner_chat_id?: string;
  };

  /** OpenAI Responses API multi-turn state: link next request to the previous response */
  previous_response_id?: string;

  /** Currently active skill name, set by activate_skill tool */
  active_skill?: string | null;

  auto_enrichment_enabled?: boolean;
  /** Legacy chat metadata; not a user setting. */
  code_mode_enabled?: boolean | null;
  auto_compact_enabled?: boolean;
  worktree?: WorktreeMeta | null;
  goal?: GoalSnapshot | null;
  pending_questions?: PendingQuestionSet[];

  parent_id?: string;
  link_type?: string;
  root_chat_id?: string;

  buddy_meta?: BuddyThreadMeta;
};

export type SuggestedChat = {
  wasSuggested: boolean;
  wasRejectedByUser?: boolean;
};

export type ToolUse = "quick" | "explore" | "agent";

export type ChatModeId = string;

export const DEFAULT_MODE: ChatModeId = "agent";

export function normalizeLegacyMode(mode: string | undefined): ChatModeId {
  if (!mode) return DEFAULT_MODE;
  const upper = mode.toUpperCase();
  switch (upper) {
    case "NO_TOOLS":
      return "explore";
    case "EXPLORE":
      return "explore";
    case "AGENT":
      return "agent";
    case "CONFIGURE":
      return "configurator";
    case "BRAINSTORM":
      return "brainstorming";
    case "PROJECT_SUMMARY":
      return "setup";
    case "SETUP":
      return "setup";
    case "TASK_PLANNER":
      return "task_planner";
    case "TASK_AGENT":
      return "task_agent";
    default:
      return mode;
  }
}

export type ThreadConfirmation = {
  pause: boolean;
  pause_reasons: ToolConfirmationPauseReason[];
  status: ToolConfirmationStatus;
};

export type SubmissionReceipt = {
  requestId: string;
  state:
    | "queued"
    | "preparing"
    | "saved"
    | "dispatched"
    | "rejected"
    | "cancelled";
  messageId?: string;
  reason?: string;
};

export type ChatThreadRuntime = {
  locally_created?: boolean;
  worker_resume_pending?: boolean;
  draft_settings?: import("./draftSettings").DraftSettingsState;
  client_draft_id?: string;
  fresh_settings_revision?: string;
  fresh_send_pending?: boolean;
  fresh_send_unknown?: boolean;
  submission_receipts?: Record<string, SubmissionReceipt>;
  submission_sequence?: number;
  submission_incarnation?: string;
  engine_instance_id?: string;
  settings_stream_id?: string;
  settings_profile?: "versioned";
  settings_baseline?: "complete" | "reasoning_unknown";
  settings_revision?: string;
  settings_last_observed_revision?: string;
  settings_intent?: import("./versionedSettings").SettingsIntent;
  /** Ephemeral server feedback only; never grants permission or gates sending. */
  review_readiness?: ReviewReadiness;
  turn_progress?: TurnProgress;
  recovery?:
    | import("../../../services/refact/chatSubscription").RecoveryRecord
    | null;
  thread: ChatThread;
  streaming: boolean;
  /** The chat stopped receiving a live reply; the next snapshot completes it. */
  reply_cut_off?: boolean;
  waiting_for_response: boolean;
  prevent_send: boolean;
  error: string | null;
  queued_items: QueuedItem[];
  command_acks?: Record<string, { accepted: boolean; result: unknown }>;
  cancelled_command_ids?: string[];
  send_immediately: boolean;
  attached_files?: import("../../../utils/attachmentFiles").DraftAttachment[];
  attached_images: ImageFile[];
  attached_text_files: TextFile[];
  background_agents: Record<string, BackgroundAgentSummary>;
  /** Legacy runtime metadata. */
  code_mode?: CodeModeStatus | null;
  pythonRuns?: Record<string, PythonRunState>;
  pythonApprovals?: Record<string, PythonApprovalRequest>;
  confirmation: ThreadConfirmation;
  /** Whether the initial snapshot has been received from the backend */
  snapshot_received: boolean;
  history?: import("../../../services/refact/chatSubscription").ChatHistoryCursor;
  /** An unloaded row changed; the next checkpoint replaces the loaded window. */
  history_resync?: boolean;
  context_rebuild_reason?:
    | import("../../../services/refact/chatSubscription").ContextRebuildReason
    | null;
  /** Why the subscription ended; cleared by the next snapshot or a Retry */
  subscription_failure?: string | null;
  /** The failure lost only live updates, so a loaded transcript stays */
  subscription_recoverable?: boolean;
  sse_status_authoritative?: boolean;
  /** Whether the engine is running segment summarization */
  is_compressing?: boolean;
  /** Latest compression attempt phase from the engine */
  compression_phase?: CompressionPhase;
  /** Latest structured compression skip/failure reason from the engine */
  compression_reason?: CompressionReason;
  compression_pulse_seq?: string;
  task_widget_expanded: boolean;
  task_goal_expanded?: boolean;
  /** Actual session state from backend (for waiting_user_input, completed, etc.) */
  session_state?: string;
  waiting_interruptible?: boolean;
  interruption?: BoardInterruption | null;
  /** Last applied chat SSE event seq for duplicate/out-of-order protection */
  last_applied_seq?: string;
  /** Fast lookup index from message_id to message index (rebuilt on snapshots/mutations) */
  message_index_by_id?: Record<string, number>;
  memory_enrichment_user_touched: boolean;
  manual_preview_items: ManualPreviewItem[];
  manual_preview_ran: boolean;
};

export type Chat = {
  metadata?: import("./metadata").ThreadMetadata;
  current_thread_id: string;
  open_thread_ids: string[];
  threads: Record<string, ChatThreadRuntime | undefined>;
  system_prompt: SystemPrompts;
  tool_use: ToolUse;
  follow_ups_enabled?: boolean;
  max_new_tokens?: number;
  sse_refresh_requested: string | string[] | null;
  /** Increments on every stream_delta to force component re-renders */
  stream_version: number;
};

export type PayloadWithId = { id: string };
export type PayloadWithChatAndNumber = { chatId: string; value: number };
export type PayloadWithChatAndMessageId = { chatId: string; messageId: string };
export type PayloadWithChatAndBoolean = { chatId: string; value: boolean };
export type PayloadWithChatAndUsage = { chatId: string; usage: Usage };
export type PayloadWithChatAndCurrentUsage = {
  chatId: string;
  n_ctx: number;
  prompt_tokens: number;
};
export type PayloadWithIdAndTitle = {
  title: string;
  isTitleGenerated: boolean;
} & PayloadWithId;

export type DetailMessage = { detail: string };

// LiteLLM streaming error format: {"error": {"message": "...", "type": "...", "code": "..."}}
export type StreamingErrorChunk = {
  error: {
    message: string;
    type: string;
    code?: string;
  };
};

function isDetailMessage(json: unknown): json is DetailMessage {
  if (!json) return false;
  if (typeof json !== "object") return false;
  return "detail" in json && typeof json.detail === "string";
}

function isStreamingError(json: unknown): json is StreamingErrorChunk {
  if (!json || typeof json !== "object") return false;
  const obj = json as Record<string, unknown>;
  if (!obj.error || typeof obj.error !== "object") return false;
  const err = obj.error as Record<string, unknown>;
  return typeof err.message === "string";
}

export function checkForDetailMessage(str: string): DetailMessage | false {
  const json = parseOrElse(str, {});
  if (isDetailMessage(json)) return json;
  // Handle LiteLLM error format by converting it to DetailMessage
  if (isStreamingError(json)) {
    return { detail: json.error.message };
  }
  return false;
}

export function isToolUse(str: string): str is ToolUse {
  if (!str) return false;
  if (typeof str !== "string") return false;
  return str === "quick" || str === "explore" || str === "agent";
}

export type LspChatMode = string;

// Helper to detect server-executed tools (already executed by LLM provider)
// These tools have IDs starting with "srvtoolu_" and should NOT be sent to backend for execution
export function isServerExecutedTool(toolCallId: string | undefined): boolean {
  return toolCallId?.startsWith("srvtoolu_") ?? false;
}
