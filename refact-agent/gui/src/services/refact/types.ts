import { LspChatMode } from "../../features/Chat";
import type { TodoItem } from "../../features/Chat/Thread/types";
import { Usage } from "./chat";
import { MCPArgs, MCPEnvs } from "./integrations";

export type ChatRole =
  | "user"
  | "assistant"
  | "error"
  | "context_file"
  | "system"
  | "tool"
  | "diff"
  | "plain_text"
  | "cd_instruction"
  | "compression_report"
  | "summarization"
  | "event"
  | "plan"
  | "goal";

export type ChatContextFile = {
  file_name: string;
  file_content: string;
  line1: number;
  line2: number;
  cursor?: number;
  usefulness?: number;
  usefullness?: number;
};

export type ToolCall = {
  function: {
    arguments: string;
    name?: string;
  };
  index: number;
  type?: "function";
  id?: string;
  attached_files?: string[];
  subchat?: string;
  subchat_log?: string[];
  started_at_ms?: number;
  completed_at_ms?: number;
};

export type ToolUsage = {
  functionName: string;
  amountOfCalls: number;
};

export type BackgroundAgentKind = "subagent" | "delegate";

export type BackgroundAgentMergeStatus =
  | "pending"
  | "merged"
  | "conflict"
  | "skipped"
  | "failed";

export type AgentQuestion = {
  id: string;
  text: string;
  answer?: string | null;
  asked_at?: string;
  answered_at?: string | null;
};

export type PendingQuestionType =
  | "yes_no"
  | "single_select"
  | "multi_select"
  | "free_text";

export type PendingQuestion = {
  id: string;
  type: PendingQuestionType;
  text: string;
  options?: string[];
};

export type PendingQuestionAnswer = {
  id: string;
  answer: boolean | string | string[];
};

export type QuestionResponseItem = {
  id: string;
  explanation?: string;
} & (
  | { disposition: "answered"; answer: boolean | string | string[] }
  | { disposition: "custom"; answer: string }
  | { disposition: "skipped" }
);

export type QuestionResponse = {
  answers: QuestionResponseItem[];
  overall_comments: string;
};

export type PendingQuestionSet = {
  tool_call_id: string;
  questions: PendingQuestion[];
  asked_at_ms: number;
  status: "pending" | "answered" | "cancelled";
  answers?: PendingQuestionAnswer[];
  resolution_id?: string;
  response_protocol_version?: number;
  response?: QuestionResponse;
  turn_client?: string;
};

export type BackgroundAgentStatus =
  | "queued"
  | "running"
  | "waiting_for_approval"
  | "completed"
  | "failed"
  | "cancelled"
  | "interrupted";

export type DeliverableContract = {
  required_sections: string[];
  output_schema?: Record<string, unknown> | null;
  evidence_required: boolean;
};

export type DeliverableStatus = {
  check: string;
  met: boolean;
  missing_sections: string[];
  schema_error?: string | null;
  evidence_missing: boolean;
};

export type HandoffGapCategory =
  | "missing_file"
  | "missing_decision"
  | "missing_message_context"
  | "ambiguous_requirement"
  | "missing_verification_command"
  | "expected_discovery"
  | "other";

export type HandoffGap = {
  category: HandoffGapCategory;
  detail: string;
  path?: string;
  extra_steps?: number;
};

export type HandoffReport = {
  sufficiency: "unknown" | "sufficient" | "gaps_reported";
  source: string;
  claimed_by: string;
  claimed_at_ms: number;
  gaps: HandoffGap[];
  notes: string[];
};

export interface BackgroundAgentToolFields {
  background_agent_id?: string;
  background_agent_kind?: BackgroundAgentKind;
  child_chat_id?: string;
  background_agent_status?: string;
  target_files?: string[];
  model?: string;
  model_type?: string;
  worktree_branch?: string;
}

export interface BackgroundAgentSummary {
  agent_id: string;
  parent_chat_id: string;
  child_chat_id: string | null;
  kind: BackgroundAgentKind;
  status: BackgroundAgentStatus;
  title: string;
  progress: string | null;
  step_count: number;
  last_activity: string | null;
  target_files: string[];
  edited_files: string[];
  diff_summary: string | null;
  conflict_summary: string | null;
  result_summary: string | null;
  error: string | null;
  started_at: string | null;
  finished_at: string | null;
  change_seq: number;
  model?: string | null;
  model_type?: string | null;
  current_tool?: string | null;
  goal_summary?: string | null;
  plan_present?: boolean;
  worktree_branch?: string | null;
  merge_status?: BackgroundAgentMergeStatus | null;
  pending_questions?: number;
  questions?: AgentQuestion[];
  tokens_used?: number;
  cost_usd?: number | null;
  deliverable?: DeliverableContract | null;
  deliverable_status?: DeliverableStatus | null;
  handoff?: HandoffReport;
}

function isToolCall(call: unknown): call is ToolCall {
  if (!call) return false;
  if (typeof call !== "object") return false;
  if (!("function" in call)) return false;
  if (!("index" in call)) return false;
  return true;
}

export const validateToolCall = (toolCall: ToolCall) => {
  if (!isToolCall(toolCall)) return false;
  try {
    JSON.parse(toolCall.function.arguments);
    return true;
  } catch {
    return false;
  }
};

type ToolContent = string | MultiModalToolContent[];

export function isToolContent(json: unknown): json is ToolContent {
  if (!json) return false;
  if (typeof json === "string") return true;
  if (Array.isArray(json)) return json.every(isMultiModalToolContent);
  return false;
}
export interface BaseToolResult extends BackgroundAgentToolFields {
  message_id?: string;
  deferred_output?: boolean;
  tool_call_id: string;
  finish_reason?: string;
  content: ToolContent;
  compression_strength?: CompressionStrength;
  tool_failed?: boolean;
  extra?: Record<string, unknown>;
}

export interface SingleModelToolResult extends BaseToolResult {
  content: string;
}
export interface MultiModalToolResult extends BaseToolResult {
  content: MultiModalToolContent[];
}

export type ToolResult = SingleModelToolResult | MultiModalToolResult;

export type ExecProcessStatus =
  | "starting"
  | "running"
  | "running_in_background"
  | "exited"
  | "failed"
  | "killed"
  | "timed_out";

export type ExecOutputChunkMetadata = {
  process_id?: string;
  seq?: number;
  stream?: string;
  text?: string;
  timestamp_ms?: number;
};

export type ExecTranscriptMetadata = {
  process_id?: string;
  found?: boolean;
  since_seq?: number;
  next_seq?: number;
  latest_seq?: number;
  chunks?: ExecOutputChunkMetadata[];
  total_bytes_appended?: number;
  total_lines_appended?: number;
  persisted_output_path?: string;
  dropped_chunks?: number;
  dropped_bytes?: number;
  truncated_chunks?: number;
  current_bytes?: number;
  max_bytes?: number;
  chunk_count?: number;
  is_truncated?: boolean;
};

export type ExecProcessMetadata = {
  process_id?: string;
  status?: ExecProcessStatus;
  status_detail?: unknown;
  mode?: string;
  service_name?: string | null;
  chat_id?: string | null;
  tool_call_id?: string | null;
  workspace?: string | null;
  command?: string;
  cwd?: string | null;
  short_description?: string;
  created_at?: number;
  created_at_ms?: number;
  started_at?: number;
  started_at_ms?: number;
  ended_at?: number | null;
  ended_at_ms?: number | null;
  duration_ms?: number;
  timeout_secs?: number;
  exit_code?: number | null;
  stream?: string;
  persisted_output_path?: string;
  bytes_written?: number;
  chunks_returned?: number;
  tty?: boolean;
  transcript?: ExecTranscriptMetadata;
};

export type ExecSingleProcessMetadata = ExecProcessMetadata & {
  process_id: string;
  status: ExecProcessStatus;
  processes?: never;
};

export type ExecProcessListMetadata = ExecProcessMetadata & {
  count?: number;
  status_filter?: string;
  scope_filter?: string;
  processes: ExecSingleProcessMetadata[];
};

export type ExecToolMetadata =
  | ExecSingleProcessMetadata
  | ExecProcessListMetadata;

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function isExecProcessStatus(
  value: unknown,
): value is ExecProcessStatus {
  return (
    value === "starting" ||
    value === "running" ||
    value === "running_in_background" ||
    value === "exited" ||
    value === "failed" ||
    value === "killed" ||
    value === "timed_out"
  );
}

export function isExecToolMetadata(value: unknown): value is ExecToolMetadata {
  if (!isRecord(value)) return false;
  if (
    typeof value.process_id === "string" &&
    isExecProcessStatus(value.status)
  ) {
    return true;
  }
  if (Array.isArray(value.processes)) {
    return value.processes.every(
      (process) =>
        isRecord(process) &&
        typeof process.process_id === "string" &&
        isExecProcessStatus(process.status),
    );
  }
  return false;
}

export function extractExecMetadata(
  extra: Record<string, unknown> | undefined,
): ExecToolMetadata | undefined {
  const exec = extra?.exec;
  return isExecToolMetadata(exec) ? exec : undefined;
}

export type ToolEnrichmentKind =
  | "path"
  | "symbol"
  | "url"
  | "citation"
  | "process"
  | "query"
  | "diff"
  | "artifact"
  | "diagnostic"
  | "agent"
  | "test"
  | "git"
  | "review";

export type ToolEnrichmentProvenance = "native" | "derived" | "heuristic";

export type ToolEnrichmentReference = {
  kind: ToolEnrichmentKind;
  target: string;
  provenance: ToolEnrichmentProvenance;
  label?: string;
  summary?: string;
  confidence?: number;
  status?: string;
  line1?: number;
  line2?: number;
  count?: number;
  source?: string;
  truncated?: boolean;
  redacted?: boolean;
  details?: {
    action?: string;
    rename_to?: string;
    hunk_count?: number;
    short_sha?: string;
    scope?: string;
    parent_chat_id?: string;
    child_chat_id?: string;
    conflict?: boolean;
    result_available?: boolean;
  };
};

export type ToolEnrichment = {
  schema_version: 1;
  references: ToolEnrichmentReference[];
  truncated?: boolean;
  privacy?: { redacted?: boolean; restricted?: boolean };
};

const TOOL_ENRICHMENT_KINDS: readonly ToolEnrichmentKind[] = [
  "path",
  "symbol",
  "url",
  "citation",
  "process",
  "query",
  "diff",
  "artifact",
  "diagnostic",
  "agent",
  "test",
  "git",
  "review",
];

const TOOL_ENRICHMENT_PROVENANCE: readonly ToolEnrichmentProvenance[] = [
  "native",
  "derived",
  "heuristic",
];

function isToolEnrichmentReference(
  value: unknown,
): value is ToolEnrichmentReference {
  if (!isRecord(value)) return false;
  if (
    !TOOL_ENRICHMENT_KINDS.includes(value.kind as ToolEnrichmentKind) ||
    typeof value.target !== "string" ||
    !TOOL_ENRICHMENT_PROVENANCE.includes(
      value.provenance as ToolEnrichmentProvenance,
    )
  ) {
    return false;
  }
  return (
    (value.label === undefined || typeof value.label === "string") &&
    (value.summary === undefined || typeof value.summary === "string") &&
    (value.status === undefined || typeof value.status === "string") &&
    (value.line1 === undefined ||
      (typeof value.line1 === "number" &&
        Number.isInteger(value.line1) &&
        value.line1 > 0)) &&
    (value.line2 === undefined ||
      (typeof value.line2 === "number" &&
        Number.isInteger(value.line2) &&
        value.line2 > 0)) &&
    (value.count === undefined ||
      (typeof value.count === "number" &&
        Number.isInteger(value.count) &&
        value.count > 0)) &&
    (value.source === undefined || typeof value.source === "string") &&
    (value.confidence === undefined ||
      (typeof value.confidence === "number" &&
        Number.isFinite(value.confidence) &&
        value.confidence >= 0 &&
        value.confidence <= 1)) &&
    (value.truncated === undefined || typeof value.truncated === "boolean") &&
    (value.redacted === undefined || typeof value.redacted === "boolean") &&
    (value.details === undefined ||
      (isRecord(value.details) &&
        (value.details.action === undefined ||
          typeof value.details.action === "string") &&
        (value.details.rename_to === undefined ||
          typeof value.details.rename_to === "string") &&
        (value.details.hunk_count === undefined ||
          typeof value.details.hunk_count === "number") &&
        (value.details.short_sha === undefined ||
          typeof value.details.short_sha === "string") &&
        (value.details.scope === undefined ||
          typeof value.details.scope === "string") &&
        (value.details.parent_chat_id === undefined ||
          typeof value.details.parent_chat_id === "string") &&
        (value.details.child_chat_id === undefined ||
          typeof value.details.child_chat_id === "string") &&
        (value.details.conflict === undefined ||
          typeof value.details.conflict === "boolean") &&
        (value.details.result_available === undefined ||
          typeof value.details.result_available === "boolean")))
  );
}

export function getToolEnrichment(
  extra: Record<string, unknown> | undefined,
): ToolEnrichment | null {
  const value = extra?.tool_enrichment;
  if (!isRecord(value) || value.schema_version !== 1) return null;
  if (!Array.isArray(value.references) || value.references.length > 32) {
    return null;
  }
  if (!value.references.every(isToolEnrichmentReference)) return null;
  if (value.truncated !== undefined && typeof value.truncated !== "boolean") {
    return null;
  }
  if (
    value.privacy !== undefined &&
    (!isRecord(value.privacy) ||
      (value.privacy.redacted !== undefined &&
        typeof value.privacy.redacted !== "boolean") ||
      (value.privacy.restricted !== undefined &&
        typeof value.privacy.restricted !== "boolean"))
  ) {
    return null;
  }
  return value as ToolEnrichment;
}

export function getToolEnrichmentPathReferences(
  extra: Record<string, unknown> | undefined,
): ToolEnrichmentReference[] {
  const enrichment = getToolEnrichment(extra);
  if (
    enrichment?.privacy?.redacted === true ||
    enrichment?.privacy?.restricted === true
  ) {
    return [];
  }
  return (
    enrichment?.references.filter(
      (reference) =>
        reference.kind === "path" &&
        reference.redacted !== true &&
        isSafeWorkspacePath(reference.target),
    ) ?? getLegacyPathEnrichmentReferences(extra)
  );
}

function isSafeWorkspacePath(value: string): boolean {
  return (
    value.length > 0 &&
    !value.startsWith("/") &&
    !value.includes("\\") &&
    value.split("/").every((component) => component !== "..")
  );
}

/** @deprecated Remove after all persisted tool results use `tool_enrichment`. */
function getLegacyPathEnrichmentReferences(
  extra: Record<string, unknown> | undefined,
): ToolEnrichmentReference[] {
  const legacy = extra?.path_enrichment;
  if (
    !isRecord(legacy) ||
    legacy.schema_version !== 1 ||
    !Array.isArray(legacy.references)
  ) {
    return [];
  }
  return legacy.references.flatMap((reference) => {
    if (
      !isRecord(reference) ||
      typeof reference.path !== "string" ||
      !isSafeWorkspacePath(reference.path)
    ) {
      return [];
    }
    const line1 = positiveInteger(reference.line1);
    const line2 = positiveInteger(reference.line2);
    if (
      (reference.line1 !== null && reference.line1 !== undefined && !line1) ||
      (reference.line2 !== null && reference.line2 !== undefined && !line2)
    ) {
      return [];
    }
    return [
      {
        kind: "path",
        target: reference.path,
        provenance: "heuristic",
        line1,
        line2,
        source:
          typeof reference.source === "string" ? reference.source : undefined,
      },
    ];
  });
}

function positiveInteger(value: unknown): number | undefined {
  return typeof value === "number" && Number.isInteger(value) && value > 0
    ? value
    : undefined;
}

export type MultiModalToolContent = {
  m_type: string;
  m_content: string;
};

export function isMultiModalToolContent(
  content: unknown,
): content is MultiModalToolContent {
  if (!content) return false;
  if (typeof content !== "object") return false;
  if (!("m_type" in content)) return false;
  if (typeof content.m_type !== "string") return false;
  if (!("m_content" in content)) return false;
  if (typeof content.m_content !== "string") return false;
  return true;
}

export function isMultiModalToolContentArray(content: ToolContent) {
  if (!Array.isArray(content)) return false;
  return content.every(isMultiModalToolContent);
}

export function isMultiModalToolResult(
  toolResult: ToolResult,
): toolResult is MultiModalToolResult {
  return isMultiModalToolContentArray(toolResult.content);
}

export function isSingleModelToolResult(toolResult: ToolResult) {
  return typeof toolResult.content === "string";
}

interface BaseMessage {
  role: ChatRole;
  deferred_output?: boolean;
  deferred_history_row?: boolean;
  message_id?: string;
  content:
    | string
    | ChatContextFile[]
    | MultiModalToolContent[]
    | DiffChunk[]
    | null
    | (UserMessageContentWithImage | ProcessedUserMessageContentWithImages)[];
  extra?: Record<string, unknown>;
}

type MessageEnvelope = Pick<
  BaseMessage,
  "message_id" | "extra" | "deferred_output" | "deferred_history_row"
>;

export interface ChatContextFileMessage extends BaseMessage {
  role: "context_file";
  content: ChatContextFile[];
  tool_call_id?: string;
}

export type AttachmentFileRef = {
  name: string;
  mime: string;
  bytes: number;
  path: string;
};

export type ChatAttachment = AttachmentFileRef & {
  type: "attachment";
  edited?: AttachmentFileRef;
  upload_model?: string;
  link_only?: true;
  as_message?: true;
  as_context?: true;
};

function attachmentFileRef(value: unknown): AttachmentFileRef | null {
  if (
    !isRecord(value) ||
    typeof value.name !== "string" ||
    typeof value.mime !== "string" ||
    typeof value.bytes !== "number" ||
    !Number.isSafeInteger(value.bytes) ||
    value.bytes < 0 ||
    value.bytes > 512 * 1024 * 1024 ||
    typeof value.path !== "string" ||
    !/^attachment-[a-f0-9]{64}\.[a-z0-9]{1,12}$/u.test(value.path)
  )
    return null;
  const { name, mime, bytes, path } = value;
  return { name, mime, bytes, path };
}

export function decodeChatAttachment(part: unknown): ChatAttachment | null {
  if (
    !isRecord(part) ||
    part.m_type !== "attachment" ||
    typeof part.m_content !== "string"
  )
    return null;
  let value: unknown;
  try {
    value = JSON.parse(part.m_content);
  } catch {
    return null;
  }
  if (!isRecord(value) || value.type !== "attachment") return null;
  const file = attachmentFileRef(value);
  const edited = attachmentFileRef(value.edited);
  if (!file || (value.edited !== undefined && !edited)) return null;
  return {
    type: "attachment",
    ...file,
    ...(edited && { edited }),
    ...(typeof value.upload_model === "string" && {
      upload_model: value.upload_model,
    }),
    ...(value.link_only === true && { link_only: true }),
    ...(value.as_message === true && { as_message: true }),
    ...(value.as_context === true && { as_context: true }),
  };
}

export type UserImage = {
  type: "image_url";
  image_url: { url: string };
};

export type UserMessageContentWithImage =
  | {
      type: "text";
      text: string;
    }
  | UserImage;

type LegacyWorkspaceCheckpoint = {
  workspace_folder: string;
  commit_hash: string;
};

export type ChatAuthor = { id: string; name: string };
export type MessageAuthor = ChatAuthor & { at_ms: number };

export function isChatAuthor(value: unknown): value is ChatAuthor {
  return (
    isRecord(value) &&
    typeof value.id === "string" &&
    value.id.trim() !== "" &&
    typeof value.name === "string" &&
    value.name.trim() !== "" &&
    !/[[\]\r\n]/u.test(value.name)
  );
}

export function isMessageAuthor(value: unknown): value is MessageAuthor {
  return (
    isChatAuthor(value) &&
    "at_ms" in value &&
    typeof value.at_ms === "number" &&
    Number.isSafeInteger(value.at_ms) &&
    value.at_ms >= 0 &&
    !Number.isNaN(new Date(value.at_ms).getTime())
  );
}

export interface UserMessage extends BaseMessage {
  role: "user";
  author?: MessageAuthor;
  content:
    | string
    | (UserMessageContentWithImage | ProcessedUserMessageContentWithImages)[];
  checkpoints?: LegacyWorkspaceCheckpoint[];
  compression_strength?: CompressionStrength;
}

export type ProcessedUserMessageContentWithImages = {
  m_type: string;
  m_content: string;
};
export type WebSearchCitation = {
  type: "web_search_result_location";
  cited_text: string;
  url: string;
  title: string;
  encrypted_index?: string;
};

export interface AssistantMessage extends BaseMessage, CostInfo {
  role: "assistant";
  content: string | null;
  reasoning_content?: string | null;
  tool_calls?: ToolCall[] | null;
  server_executed_tools?: ToolCall[] | null;
  server_content_blocks?: unknown[] | null;
  thinking_blocks?: ThinkingBlock[] | null;
  citations?: WebSearchCitation[] | null;
  finish_reason?: "stop" | "length" | "abort" | "tool_calls" | "error" | null;
  usage?: Usage | null;
  summarized_token_estimate?: number;
  summarization_tier?: string;
  compression?: LlmSegmentSummaryCompressionMetadata;
  extra?: Record<string, unknown>;
}

export type UserErrorCategory =
  | "ProviderTransient"
  | "ProviderRateLimit"
  | "ContextTooLarge"
  | "AuthenticationFailed"
  | "ModelUnavailable"
  | "BillingQuota"
  | "InvalidRequest"
  | "NetworkFailure"
  | "StreamCorrupted"
  | "ToolSchemaInvalid"
  | "ContentPolicy"
  | "Privacy"
  | "Unknown";

export type UserErrorInfo = {
  category: UserErrorCategory;
  title: string;
  explanation: string;
  suggested_action: string;
  is_retryable: boolean;
  raw_error?: string;
};

export type RetryStatus = {
  attempt: number;
  max_attempts: number;
  delay_secs: number;
  in_progress: boolean;
};

export interface ErrorMessage extends BaseMessage {
  role: "error";
  content: string;
  error_info?: UserErrorInfo;
  retry_status?: RetryStatus;
  repeat_count?: number;
}

export interface ToolCallMessage extends AssistantMessage {
  tool_calls: ToolCall[];
}

export interface SystemMessage extends BaseMessage {
  role: "system";
  content: string;
}

export interface ToolMessage extends BaseMessage, BackgroundAgentToolFields {
  role: "tool";
  content: string | MultiModalToolContent[];
  tool_call_id: string;
  tool_failed?: boolean;
  compression_strength?: CompressionStrength;
  extra?: Record<string, unknown>;
}

export type DiffChunk = {
  file_name: string;
  file_action: string;
  line1: number;
  line2: number;
  lines_remove: string;
  lines_add: string;
  lines_before?: string | null;
  lines_after?: string | null;
  file_name_rename?: string | null;
  application_details?: string;
};

export function isDiffChunk(json: unknown) {
  if (!json) {
    return false;
  }
  if (typeof json !== "object") {
    return false;
  }
  if (!("file_name" in json) || typeof json.file_name !== "string") {
    return false;
  }
  if (!("file_action" in json) || typeof json.file_action !== "string") {
    return false;
  }
  if (!("line1" in json) || typeof json.line1 !== "number") {
    return false;
  }
  if (!("line2" in json) || typeof json.line2 !== "number") {
    return false;
  }
  if (!("lines_remove" in json) || typeof json.lines_remove !== "string") {
    return false;
  }
  if (!("lines_add" in json) || typeof json.lines_add !== "string") {
    return false;
  }
  return true;
}
export interface DiffMessage extends BaseMessage {
  role: "diff";
  content: DiffChunk[];
  tool_call_id: string;
}

export function isUserMessage(message: ChatMessage): message is UserMessage {
  return message.role === "user";
}

export interface PlainTextMessage extends BaseMessage {
  role: "plain_text";
  content: string;
}

export interface CDInstructionMessage extends BaseMessage {
  role: "cd_instruction";
  content: string;
}

export type SummarizationTier =
  | "tier0_deterministic"
  | "tier1_llm"
  | "tier1_merged"
  | "tier2_reactive";

export type CompressionInsertMode = string;

export type LlmSegmentSummaryCompressionMetadata = Record<string, unknown> & {
  kind: "llm_segment_summary";
  schema_version?: number;
  insert_mode?: CompressionInsertMode;
  source_hash?: string;
  source_message_ids?: string[];
  summarized_source_message_ids?: string[];
  preserved_source_message_ids?: string[];
  created_at?: string;
  summary_model?: string;
};

function isLlmSegmentSummaryCompressionMetadata(
  value: unknown,
): value is LlmSegmentSummaryCompressionMetadata {
  return isRecord(value) && value.kind === "llm_segment_summary";
}

export function getAssistantCompressionMetadata(message: {
  extra?: Record<string, unknown>;
  compression?: unknown;
}): LlmSegmentSummaryCompressionMetadata | null {
  const nested = message.extra?.compression;
  if (isLlmSegmentSummaryCompressionMetadata(nested)) return nested;
  if (isLlmSegmentSummaryCompressionMetadata(message.compression)) {
    return message.compression;
  }
  return null;
}

export interface SummarizationMessage extends BaseMessage {
  role: "summarization";
  content: string;
  paired_summary_content?: string;
  summarized_range?: [number, number];
  summarization_tier?: SummarizationTier;
  summarized_token_estimate?: number;
  compression?: LlmSegmentSummaryCompressionMetadata;
  compression_report?: unknown;
}

export type ChatCompressionReportMetadata = {
  kind: "chat_compression_report";
  compression_kind?: string;
  insert_mode?: CompressionInsertMode;
  source_message_count?: number;
  source_message_ids?: string[];
  summarized_source_message_ids?: string[];
  preserved_source_message_ids?: string[];
  source_hash?: string;
  summary_model?: string;
  context_files_removed?: number;
  context_messages_dropped?: number;
  tool_results_truncated?: number;
  preserved_context_file_count?: number;
  compressed_tool_output_count?: number;
  tokens_before?: number;
  tokens_after?: number;
  estimated_tokens_saved?: number;
  reduction_percent?: number;
};

const CHAT_COMPRESSION_REPORT_NUMBER_FIELDS = [
  "source_message_count",
  "context_files_removed",
  "context_messages_dropped",
  "tool_results_truncated",
  "preserved_context_file_count",
  "compressed_tool_output_count",
  "tokens_before",
  "tokens_after",
  "estimated_tokens_saved",
  "reduction_percent",
] as const satisfies readonly (keyof ChatCompressionReportMetadata)[];

const CHAT_COMPRESSION_REPORT_STRING_FIELDS = [
  "compression_kind",
  "insert_mode",
  "source_hash",
  "summary_model",
] as const satisfies readonly (keyof ChatCompressionReportMetadata)[];

function hasOptionalNumberField(
  record: Record<string, unknown>,
  key: (typeof CHAT_COMPRESSION_REPORT_NUMBER_FIELDS)[number],
): boolean {
  const value = record[key];
  return (
    value === undefined || (typeof value === "number" && Number.isFinite(value))
  );
}

function hasOptionalStringField(
  record: Record<string, unknown>,
  key: (typeof CHAT_COMPRESSION_REPORT_STRING_FIELDS)[number],
): boolean {
  const value = record[key];
  return value === undefined || typeof value === "string";
}

function hasOptionalStringArrayField(
  record: Record<string, unknown>,
  key:
    | "source_message_ids"
    | "summarized_source_message_ids"
    | "preserved_source_message_ids",
): boolean {
  const value = record[key];
  return (
    value === undefined ||
    (Array.isArray(value) && value.every((item) => typeof item === "string"))
  );
}

function isChatCompressionReportMetadata(
  value: unknown,
): value is ChatCompressionReportMetadata {
  return (
    isRecord(value) &&
    value.kind === "chat_compression_report" &&
    CHAT_COMPRESSION_REPORT_NUMBER_FIELDS.every((key) =>
      hasOptionalNumberField(value, key),
    ) &&
    CHAT_COMPRESSION_REPORT_STRING_FIELDS.every((key) =>
      hasOptionalStringField(value, key),
    ) &&
    hasOptionalStringArrayField(value, "source_message_ids") &&
    hasOptionalStringArrayField(value, "summarized_source_message_ids") &&
    hasOptionalStringArrayField(value, "preserved_source_message_ids")
  );
}

export function getCompressionReportMetadata(message: {
  extra?: Record<string, unknown>;
  compression_report?: unknown;
}): ChatCompressionReportMetadata | null {
  const nested = message.extra?.compression_report;
  if (isChatCompressionReportMetadata(nested)) return nested;
  if (isChatCompressionReportMetadata(message.compression_report)) {
    return message.compression_report;
  }
  return null;
}

/**
 * Unified context rebuild (schema_version 1).
 *
 * The engine emits a `compression_report` message whose flattened
 * `compression_report` metadata (mirrored into `extra.compression_report`)
 * carries the FULL rebuilt active context inside `payload.messages`. The stored
 * transcript keeps every original message so the archive stays browseable; only
 * "what the model actually sees" is derived from the newest report payload plus
 * the messages that follow it.
 *
 * Deliberately strict: an unknown `schema_version` or a malformed `payload`
 * blocks the active-context computation instead of silently falling back to the
 * raw transcript, because a wrong active context is worse than a visible error.
 */
export type ReconstructedHistoryMetadata = {
  kind: "reconstructed_history";
  schema_version: number;
  payload: { messages: ChatMessage[] };
  source_version?: number;
  model?: string;
  trigger?: string;
  from_mode?: string;
  to_mode?: string;
  metrics?: unknown;
};

export const RECONSTRUCTED_HISTORY_SCHEMA_VERSION = 1;

export type ReconstructedHistoryParse =
  | { ok: true; metadata: ReconstructedHistoryMetadata }
  | { ok: false; reason: "unsupported_schema_version" | "malformed_payload" };

/**
 * Returns null when the value is not a reconstructed-history report at all
 * (e.g. a deterministic `chat_compression_report`), so callers can keep static
 * reports out of anchor selection. Returns an `ok: false` parse when the value
 * claims to be one but cannot be trusted.
 */
function hasNonStaticReportMetadata(message: Record<string, unknown>): boolean {
  const extra = isRecord(message.extra) ? message.extra : {};
  const report = message.compression_report ?? extra.compression_report;
  return (
    report !== undefined &&
    !(
      message.role === "compression_report" &&
      isRecord(report) &&
      report.kind === "chat_compression_report"
    )
  );
}

export function parseReconstructedHistoryMetadata(
  value: unknown,
): ReconstructedHistoryParse | null {
  if (value === undefined) return null;
  if (isRecord(value) && value.kind === "chat_compression_report") return null;
  if (!isRecord(value) || value.kind !== "reconstructed_history") {
    return { ok: false, reason: "malformed_payload" };
  }
  if (value.schema_version !== RECONSTRUCTED_HISTORY_SCHEMA_VERSION) {
    return { ok: false, reason: "unsupported_schema_version" };
  }
  const stack: { value: unknown; depth: number }[] = [{ value, depth: 0 }];
  while (stack.length) {
    const entry = stack.pop();
    if (!entry) break;
    if (entry.depth > 64) return { ok: false, reason: "malformed_payload" };
    if (Array.isArray(entry.value) || isRecord(entry.value)) {
      for (const child of Object.values(entry.value))
        stack.push({ value: child, depth: entry.depth + 1 });
    }
  }
  for (const key of ["model", "trigger", "from_mode", "to_mode"]) {
    if (value[key] != null && typeof value[key] !== "string")
      return { ok: false, reason: "malformed_payload" };
  }
  if (
    value.source_version != null &&
    (typeof value.source_version !== "number" ||
      !Number.isSafeInteger(value.source_version) ||
      value.source_version < 0)
  )
    return { ok: false, reason: "malformed_payload" };
  const payload = value.payload;
  if (
    !isRecord(payload) ||
    !Array.isArray(payload.messages) ||
    payload.messages.length === 0
  ) {
    return { ok: false, reason: "malformed_payload" };
  }
  for (const message of payload.messages as unknown[]) {
    if (
      !isRecord(message) ||
      typeof message.role !== "string" ||
      !message.role.trim() ||
      typeof message.message_id !== "string" ||
      !message.message_id ||
      !(
        typeof message.content === "string" || Array.isArray(message.content)
      ) ||
      isLegacyContextSummary(message) ||
      hasNonStaticReportMetadata(message)
    ) {
      return { ok: false, reason: "malformed_payload" };
    }
  }
  return {
    ok: true,
    metadata: {
      kind: "reconstructed_history",
      schema_version: RECONSTRUCTED_HISTORY_SCHEMA_VERSION,
      payload: { messages: payload.messages as ChatMessage[] },
      source_version:
        typeof value.source_version === "number" &&
        Number.isFinite(value.source_version)
          ? value.source_version
          : undefined,
      model: typeof value.model === "string" ? value.model : undefined,
      trigger: typeof value.trigger === "string" ? value.trigger : undefined,
      from_mode:
        typeof value.from_mode === "string" ? value.from_mode : undefined,
      to_mode: typeof value.to_mode === "string" ? value.to_mode : undefined,
      metrics: value.metrics,
    },
  };
}

/**
 * Reads the reconstructed-history report off a message, checking the flattened
 * field first and then `extra`, mirroring `getCompressionReportMetadata`.
 */
/** Shared precise legacy recognition. Static reports never require rebuilding. */
export function isLegacyContextSummary(message: {
  role?: unknown;
  extra?: unknown;
  compression_report?: unknown;
  compression?: unknown;
  summarized_range?: unknown;
  summarized_source_message_ids?: unknown;
}): boolean {
  const extra = isRecord(message.extra) ? message.extra : {};
  const report = message.compression_report ?? extra.compression_report;
  if (
    isRecord(report) &&
    (report.kind === "reconstructed_history" ||
      (message.role === "compression_report" &&
        report.kind === "chat_compression_report"))
  )
    return false;
  const compression = message.compression ?? extra.compression;
  return (
    message.summarized_range != null ||
    message.summarized_source_message_ids !== undefined ||
    extra.summarized_source_message_ids !== undefined ||
    (isRecord(compression) &&
      (compression.kind === "llm_segment_summary" ||
        compression.summarized_source_message_ids !== undefined))
  );
}

export function getReconstructedHistoryMetadata(message: {
  role?: unknown;
  extra?: unknown;
  compression_report?: unknown;
}): ReconstructedHistoryParse | null {
  const extra = isRecord(message.extra) ? message.extra : {};
  const value =
    message.compression_report !== undefined
      ? message.compression_report
      : extra.compression_report;
  if (value === undefined || isLegacyContextSummary(message)) return null;
  if (
    isRecord(value) &&
    value.kind === "chat_compression_report" &&
    message.role === "compression_report"
  )
    return null;
  if (message.role !== "compression_report")
    return { ok: false, reason: "malformed_payload" };
  return parseReconstructedHistoryMetadata(value);
}

export type CompressionReportExtra = Record<string, unknown> & {
  compression_report?: unknown;
};

export interface CompressionReportMessage extends BaseMessage {
  role: "compression_report";
  content: string;
  summarization_tier?: SummarizationTier;
  summarized_token_estimate?: number;
  compression_report?: unknown;
  extra?: CompressionReportExtra;
}

export type GoalStatus =
  | "active"
  | "verifying"
  | "paused"
  | "completed"
  | "stopped"
  | "budget_exhausted"
  | "no_progress"
  | "transferred";

export type GoalBudget = {
  supervised?: boolean;
  max_turns?: number | null;
  max_minutes?: number | null;
  max_tokens?: number | null;
  cooldown_ms: number;
  no_progress_token_threshold: number;
  no_progress_turns?: number | null;
};

export type GoalProgress = {
  turns_used: number;
  tokens_used: number;
  started_at_ms: number;
  no_progress_turns: number;
  last_nudge_at_ms: number;
};

export type GoalAttempt = {
  at_ms: number;
  trigger: string;
  verdict: string;
  gaps: string[];
  verifier_reply: string;
};

export type GoalEvent = {
  at_ms: number;
  kind: string;
  text: string;
};

export type GoalPlanSnapshot = {
  content: string;
  mode: string;
  version: number;
  created_at_ms: number;
  delta_count: number;
  checkpoint: {
    revision: number;
    folded_deltas: number;
    approved_message_id: string;
    approved_version: number;
    approved_by: string;
    approved_at_ms: number;
  } | null;
  history?: { seq: number; content: string }[];
};

export type WorkProgress = {
  position: {
    stage?: {
      label: string;
      link?: { kind: "plan_task" | "criterion"; id: string };
    };
    activity?: string;
    next_decision?: {
      description: string;
      owner:
        | { kind: "user" }
        | { kind: "chat" | "check" | "external"; id: string };
    };
    blocker?: {
      description: string;
      state: "blocked" | "waiting" | "paused" | "abandoned" | "unknown";
      subject?:
        | { kind: "process"; process_id: string }
        | { kind: "child"; agent_id: string }
        | { kind: "event"; name: string }
        | { kind: "deadline"; until_ms: number };
    };
  };
  last_meaningful_progress?: {
    at_ms: number;
    chat_id: string;
    tool_call_id?: string;
    goal_content_revision: number;
    result: string;
  };
};

export type GoalSnapshot = {
  owner?: { kind: "chat" | "task"; id: string };
  revision?: number;
  plan?: GoalPlanSnapshot | null;
  tasks?: TodoItem[];
  content: string;
  version: number;
  active: boolean;
  status: GoalStatus;
  stop_reason?: string | null;
  budget: GoalBudget;
  progress: GoalProgress;
  work_progress?: WorkProgress;
  attempts: GoalAttempt[];
  events: GoalEvent[];
  transferred_from?: string | null;
  transferred_to?: string | null;
};

export type GoalMetadata = {
  mode?: string;
  version?: number;
  created_at_ms?: number;
  supersedes?: string | null;
  active?: boolean;
  budget?: GoalBudget;
  truncated?: boolean;
  original_chars?: number;
};

export type GoalMessage = Omit<MessageEnvelope, "extra"> & {
  role: "goal";
  content: string;
  extra?: Record<string, unknown> & { goal?: unknown };
  goal?: unknown;
};

function hasOptionalNumberOrNullField(
  record: Record<string, unknown>,
  key: "max_turns" | "max_minutes" | "max_tokens" | "no_progress_turns",
): boolean {
  const value = record[key];
  return value === undefined || value === null || typeof value === "number";
}

function isGoalBudget(value: unknown): value is GoalBudget {
  if (!isRecord(value)) return false;
  return (
    hasOptionalNumberOrNullField(value, "max_turns") &&
    hasOptionalNumberOrNullField(value, "max_minutes") &&
    hasOptionalNumberOrNullField(value, "max_tokens") &&
    typeof value.cooldown_ms === "number" &&
    typeof value.no_progress_token_threshold === "number" &&
    hasOptionalNumberOrNullField(value, "no_progress_turns")
  );
}

export function getGoalMetadata(message: GoalMessage): GoalMetadata {
  const rawGoal = message.extra?.goal ?? message.goal;
  if (!isRecord(rawGoal)) return {};

  const metadata: GoalMetadata = {};
  if (typeof rawGoal.mode === "string" && rawGoal.mode.length > 0) {
    metadata.mode = rawGoal.mode;
  }
  if (typeof rawGoal.version === "number" && Number.isFinite(rawGoal.version)) {
    metadata.version = rawGoal.version;
  }
  if (
    typeof rawGoal.created_at_ms === "number" &&
    Number.isFinite(rawGoal.created_at_ms)
  ) {
    metadata.created_at_ms = rawGoal.created_at_ms;
  }
  if (typeof rawGoal.supersedes === "string" || rawGoal.supersedes === null) {
    metadata.supersedes = rawGoal.supersedes;
  }
  if (typeof rawGoal.active === "boolean") {
    metadata.active = rawGoal.active;
  }
  if (isGoalBudget(rawGoal.budget)) {
    metadata.budget = rawGoal.budget;
  }
  if (typeof rawGoal.truncated === "boolean") {
    metadata.truncated = rawGoal.truncated;
  }
  if (
    typeof rawGoal.original_chars === "number" &&
    Number.isFinite(rawGoal.original_chars)
  ) {
    metadata.original_chars = rawGoal.original_chars;
  }
  return metadata;
}

export type EventSubkind =
  | "mode_switch"
  | "tool_decision"
  | "ide_callback"
  | "process_completed"
  | "cron_fire"
  | "tick"
  | "summarization_marker"
  | "verifier_report"
  | "cancellation_note"
  | "plan_delta"
  | "goal_delta"
  | "goal_pursuit"
  | "background_result"
  | "system_notice";

export type EventMetadata = {
  subkind: string;
  source: string;
  payload?: unknown;
};

export type EventContent = string | MultiModalToolContent[];

export type EventMessage = MessageEnvelope & {
  role: "event";
  content: EventContent;
  subkind: string;
  source: string;
  payload?: unknown;
  event?: unknown;
};

export function isEventSubkind(value: unknown): value is EventSubkind {
  return (
    value === "mode_switch" ||
    value === "tool_decision" ||
    value === "ide_callback" ||
    value === "process_completed" ||
    value === "cron_fire" ||
    value === "tick" ||
    value === "summarization_marker" ||
    value === "verifier_report" ||
    value === "cancellation_note" ||
    value === "plan_delta" ||
    value === "goal_delta" ||
    value === "goal_pursuit" ||
    value === "background_result" ||
    value === "system_notice"
  );
}

export function eventContentText(content: unknown): string {
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return "";
  return content
    .filter(
      (part): part is MultiModalToolContent =>
        isMultiModalToolContent(part) && part.m_type === "text",
    )
    .map((part) => part.m_content)
    .join("\n\n");
}

export function eventContentAttachments(
  content: unknown,
): MultiModalToolContent[] {
  if (!Array.isArray(content)) return [];
  return content.filter(
    (part): part is MultiModalToolContent =>
      isMultiModalToolContent(part) &&
      part.m_type !== "text" &&
      part.m_content.length > 0,
  );
}

export function getEventMetadata(message: EventMessage): EventMetadata | null {
  const backendEvent = isRecord(message.extra?.event)
    ? message.extra.event
    : isRecord(message.event)
      ? message.event
      : null;
  const subkind =
    typeof backendEvent?.subkind === "string"
      ? backendEvent.subkind
      : typeof message.subkind === "string"
        ? message.subkind
        : null;
  if (!subkind) return null;

  const source =
    typeof backendEvent?.source === "string"
      ? backendEvent.source
      : typeof message.source === "string"
        ? message.source
        : "";
  const payload = backendEvent?.payload ?? message.payload;
  return payload === undefined
    ? { subkind, source }
    : { subkind, source, payload };
}

export function normalizeEventMessageMetadata(
  message: EventMessage,
): EventMessage {
  const metadata = getEventMetadata(message);
  if (!metadata) return message;
  if (
    message.subkind === metadata.subkind &&
    message.source === metadata.source &&
    message.payload === metadata.payload
  ) {
    return message;
  }
  return { ...message, ...metadata };
}

export type PlanMetadata = {
  mode?: string;
  version?: number;
  created_at_ms?: number;
  supersedes?: string | null;
};

export type PlanMessage = Omit<MessageEnvelope, "extra"> & {
  role: "plan";
  content: string;
  extra?: Record<string, unknown> & { plan?: unknown };
  plan?: unknown;
};

export function getPlanMetadata(message: PlanMessage): PlanMetadata {
  const rawPlan = message.extra?.plan ?? message.plan;
  if (!isRecord(rawPlan)) return {};

  const metadata: PlanMetadata = {};
  if (typeof rawPlan.mode === "string" && rawPlan.mode.length > 0) {
    metadata.mode = rawPlan.mode;
  }
  if (typeof rawPlan.version === "number" && Number.isFinite(rawPlan.version)) {
    metadata.version = rawPlan.version;
  }
  if (
    typeof rawPlan.created_at_ms === "number" &&
    Number.isFinite(rawPlan.created_at_ms)
  ) {
    metadata.created_at_ms = rawPlan.created_at_ms;
  }
  if (typeof rawPlan.supersedes === "string" || rawPlan.supersedes === null) {
    metadata.supersedes = rawPlan.supersedes;
  }
  return metadata;
}

export function isSummarizationMessage(
  message: ChatMessage,
): message is SummarizationMessage {
  return message.role === "summarization";
}

export function isCompressionReportMessage(
  message: ChatMessage,
): message is CompressionReportMessage {
  return message.role === "compression_report";
}

export function isCompressedAssistantMessage(
  message: ChatMessage,
): message is AssistantMessage {
  return (
    message.role === "assistant" &&
    getAssistantCompressionMetadata(message) !== null
  );
}

type NormalizedExtraMetadata =
  | LlmSegmentSummaryCompressionMetadata
  | ChatCompressionReportMetadata;

function withNormalizedExtraMetadata(
  extra: Record<string, unknown> | undefined,
  key: "compression" | "compression_report",
  metadata: NormalizedExtraMetadata | null,
): Record<string, unknown> | undefined {
  if (metadata === null) return extra;
  return { ...(extra ?? {}), [key]: metadata };
}

const KNOWN_SUMMARIZATION_TIERS: readonly SummarizationTier[] = [
  "tier0_deterministic",
  "tier1_llm",
  "tier1_merged",
  "tier2_reactive",
];

// Engine summary messages stamp `summarization_tier` with the compression kind
// ("llm_segment_summary"); reports carry real tier values. Pass known tiers
// through so future engine tiers (e.g. merged-history) label correctly, and
// fall back per message kind for everything else.
function normalizeSummarizationTier(
  tier: string | undefined,
  fallback: SummarizationTier,
): SummarizationTier {
  return KNOWN_SUMMARIZATION_TIERS.find((known) => known === tier) ?? fallback;
}

export function syntheticSummarizationMessage(
  msg: AssistantMessage,
): SummarizationMessage {
  const compression = getAssistantCompressionMetadata(msg);
  return {
    role: "summarization",
    content: typeof msg.content === "string" ? msg.content : "",
    message_id: msg.message_id,
    summarization_tier: normalizeSummarizationTier(
      msg.summarization_tier,
      "tier1_llm",
    ),
    summarized_token_estimate:
      typeof msg.summarized_token_estimate === "number"
        ? msg.summarized_token_estimate
        : undefined,
    compression: compression ?? undefined,
    extra: withNormalizedExtraMetadata(msg.extra, "compression", compression),
  };
}

export function syntheticCompressionReportMessage(
  msg: CompressionReportMessage,
): SummarizationMessage {
  const compressionReport = getCompressionReportMetadata(msg);
  return {
    role: "summarization",
    content: msg.content,
    message_id: msg.message_id,
    summarization_tier: normalizeSummarizationTier(
      msg.summarization_tier,
      "tier2_reactive",
    ),
    summarized_token_estimate:
      typeof msg.summarized_token_estimate === "number"
        ? msg.summarized_token_estimate
        : undefined,
    compression_report: msg.compression_report ?? msg.extra?.compression_report,
    extra: withNormalizedExtraMetadata(
      msg.extra,
      "compression_report",
      compressionReport,
    ),
  };
}

export function isEventMessage(message: ChatMessage): message is EventMessage {
  return message.role === "event" && getEventMetadata(message) !== null;
}

export function isVisibleCompressionFailureEvent(
  message: ChatMessage,
): message is EventMessage {
  if (!isEventMessage(message)) return false;
  const metadata = getEventMetadata(message);
  return (
    metadata?.subkind === "system_notice" &&
    metadata.source === "chat.summarizer" &&
    eventContentText(message.content).startsWith("Context compression failed:")
  );
}

export function isPlanMessage(message: ChatMessage): message is PlanMessage {
  return message.role === "plan";
}

export function isGoalMessage(message: ChatMessage): message is GoalMessage {
  return message.role === "goal";
}

export type ChatMessage =
  | UserMessage
  | AssistantMessage
  | ErrorMessage
  | ChatContextFileMessage
  | SystemMessage
  | ToolMessage
  | DiffMessage
  | PlainTextMessage
  | CDInstructionMessage
  | CompressionReportMessage
  | SummarizationMessage
  | EventMessage
  | PlanMessage
  | GoalMessage;

export type ChatMessages = ChatMessage[];

export type ChatMeta = {
  current_config_file?: string | undefined;
  chat_id?: string | undefined;
  request_attempt_id?: string | undefined;
  chat_mode: LspChatMode;
};

export function isChatContextFileMessage(
  message: ChatMessage,
): message is ChatContextFileMessage {
  return message.role === "context_file" && Array.isArray(message.content);
}

export function isAssistantMessage(
  message: ChatMessage,
): message is AssistantMessage {
  return message.role === "assistant";
}

export function isErrorMessage(message: ChatMessage): message is ErrorMessage {
  return message.role === "error";
}

export function isToolMessage(message: ChatMessage): message is ToolMessage {
  return message.role === "tool";
}

export function isDiffMessage(message: ChatMessage): message is DiffMessage {
  return message.role === "diff" && Array.isArray(message.content);
}

export function isSystemMessage(
  message: ChatMessage,
): message is SystemMessage {
  return message.role === "system";
}

export function isToolCallMessage(
  message: ChatMessage,
): message is ToolCallMessage {
  if (!isAssistantMessage(message)) return false;
  const tool_calls = message.tool_calls;
  if (!tool_calls) return false;
  return tool_calls.every(isToolCall);
}

export function isPlainTextMessage(
  message: ChatMessage,
): message is PlainTextMessage {
  return message.role === "plain_text";
}

export function isCDInstructionMessage(
  message: ChatMessage,
): message is CDInstructionMessage {
  return message.role === "cd_instruction";
}

interface BaseDelta {
  role?: ChatRole | null;
  provider_specific_fields?: {
    citation?: WebSearchCitation;
    thinking_blocks?: ThinkingBlock[];
  } | null;
}

interface AssistantDelta extends BaseDelta {
  role?: "assistant" | null;
  content?: string | null;
  reasoning_content?: string | null;
  tool_calls?: ToolCall[] | null;
  thinking_blocks?: ThinkingBlock[] | null;
}

export function isAssistantDelta(delta: unknown): delta is AssistantDelta {
  if (!delta) return false;
  if (typeof delta !== "object") return false;
  if ("role" in delta) {
    if (delta.role === null) return true;
    if (delta.role !== "assistant") return false;
  }
  if (!("content" in delta)) return false;
  if ("reasoning_content" in delta) {
    // reasoning_content is optional, but if present, must be a string
    if (
      delta.reasoning_content !== null &&
      typeof delta.reasoning_content !== "string"
    )
      return false;
  }
  if (typeof delta.content !== "string") return false;
  return true;
}
interface ChatContextFileDelta extends BaseDelta {
  role: "context_file";
  content: ChatContextFile[];
}

export function isChatContextFileDelta(
  delta: unknown,
): delta is ChatContextFileDelta {
  if (!delta) return false;
  if (typeof delta !== "object") return false;
  if (!("role" in delta)) return false;
  return delta.role === "context_file";
}

interface ToolCallDelta extends BaseDelta {
  tool_calls: ToolCall[];
}

export function isToolCallDelta(delta: unknown): delta is ToolCallDelta {
  if (!delta) return false;
  if (typeof delta !== "object") return false;
  if (!("tool_calls" in delta)) return false;
  if (delta.tool_calls === null) return false;
  return Array.isArray(delta.tool_calls);
}

export type ResponsesReasoningSummaryEntry = {
  type?: string;
  text?: unknown;
};

export type ThinkingBlock = {
  type?: "thinking" | "reasoning";
  thinking?: null | string;
  signature?: null | string;
  summary?: (ResponsesReasoningSummaryEntry | null)[] | null;
  encrypted_content?: string | null;
  content?: unknown[] | null;
};

interface ThinkingBlocksDelta extends BaseDelta {
  thinking_blocks?: ThinkingBlock[];
  reasoning_content?: string | null;
}

export function isThinkingBlocksDelta(
  delta: unknown,
): delta is ThinkingBlocksDelta {
  if (!delta) return false;
  if (typeof delta !== "object") return false;
  if ("reasoning_content" in delta) {
    // reasoning_content is optional, but if present, must be a string
    if (
      delta.reasoning_content !== null &&
      typeof delta.reasoning_content !== "string"
    )
      return false;
  }
  if ("thinking_blocks" in delta) {
    if (delta.thinking_blocks === null) return false;
    return Array.isArray(delta.thinking_blocks);
  }
  return false;
}

type Delta =
  | ThinkingBlocksDelta
  | AssistantDelta
  | ChatContextFileDelta
  | ToolCallDelta
  | BaseDelta;

export type ChatChoice = {
  delta: Delta;
  finish_reason?: "stop" | "length" | "abort" | "tool_calls" | "error" | null;
  index: number;
};

export type ChatUserMessageResponse =
  | {
      id: string;
      role: "user" | "context_file" | "context_memory";
      content: string;
      checkpoints?: LegacyWorkspaceCheckpoint[];
      compression_strength?: CompressionStrength;
    }
  | {
      id: string;
      role: "user";
      content:
        | string
        | (
            | UserMessageContentWithImage
            | ProcessedUserMessageContentWithImages
          )[];
      checkpoints?: LegacyWorkspaceCheckpoint[];
      compression_strength?: CompressionStrength;
    };

export type ToolResponse = {
  id: string;
  role: "tool";
  tool_failed?: boolean;
} & ToolResult;

export function isChatUserMessageResponse(
  json: unknown,
): json is ChatUserMessageResponse {
  if (!json) return false;
  if (typeof json !== "object") return false;
  if (!("id" in json)) return false;
  if (!("content" in json)) return false;
  if (!("role" in json)) return false;
  return (
    json.role === "user" ||
    json.role === "context_file" ||
    json.role === "context_memory"
  );
}

export type UserMessageResponse = ChatUserMessageResponse & {
  role: "user";
};

export function isUserResponse(json: unknown): json is UserMessageResponse {
  if (!isChatUserMessageResponse(json)) return false;
  return json.role === "user";
}

export type ContextFileResponse = ChatUserMessageResponse & {
  role: "context_file";
};

export function isContextFileResponse(
  json: unknown,
): json is ContextFileResponse {
  if (!isChatUserMessageResponse(json)) return false;
  return json.role === "context_file";
}

export type SubchatContextFileResponse = {
  content: string;
  role: "context_file";
};

export function isSubchatContextFileResponse(
  json: unknown,
): json is SubchatContextFileResponse {
  if (!json) return false;
  if (typeof json !== "object") return false;
  if (!("content" in json)) return false;
  if (!("role" in json)) return false;
  return json.role === "context_file";
}

export type ContextMemoryResponse = ChatUserMessageResponse & {
  role: "context_memory";
};

export function isContextMemoryResponse(
  json: unknown,
): json is ContextMemoryResponse {
  if (!isChatUserMessageResponse(json)) return false;
  return json.role === "context_memory";
}

export function isToolResponse(json: unknown): json is ToolResponse {
  if (!json) return false;
  if (typeof json !== "object") return false;
  if (!("content" in json)) return false;
  if (!("role" in json)) return false;
  if (!("tool_call_id" in json)) return false;
  if (!("tool_failed" in json)) return false;
  return json.role === "tool";
}

export type DiffResponse = {
  role: "diff";
  content: string;
  tool_call_id: string;
};

export function isDiffResponse(json: unknown): json is DiffResponse {
  if (!json) return false;
  if (typeof json !== "object") return false;
  if (!("content" in json)) return false;
  if (!("role" in json)) return false;
  return json.role === "diff";
}
export interface PlainTextResponse {
  role: "plain_text";
  content: string;
  tool_call_id: string;
  tool_calls?: ToolCall[];
}

export function isPlainTextResponse(json: unknown): json is PlainTextResponse {
  if (!json) return false;
  if (typeof json !== "object") return false;
  if (!("role" in json)) return false;
  return json.role === "plain_text";
}

export type SubchatResponse = {
  add_message: ChatResponse;
  subchat_id: string;
  tool_call_id: string;
};

export function isSubchatResponse(json: unknown): json is SubchatResponse {
  if (!json) return false;
  if (typeof json !== "object") return false;
  if (!("add_message" in json)) return false;
  if (!("subchat_id" in json)) return false;
  if (!("tool_call_id" in json)) return false;
  return true;
}

export function isSystemResponse(json: unknown): json is SystemMessage {
  if (!json) return false;
  if (typeof json !== "object") return false;
  if (!("role" in json)) return false;
  return json.role === "system";
}

export function isCDInstructionResponse(
  json: unknown,
): json is CDInstructionMessage {
  if (!json) return false;
  if (typeof json !== "object") return false;
  if (!("role" in json)) return false;
  return json.role === "cd_instruction";
}

import type { MeteringUsd } from "./chat";
export type { MeteringUsd };

type CostInfo = {
  metering_prompt_tokens_n?: number;
  metering_generated_tokens_n?: number;
  metering_cache_creation_tokens_n?: number;
  metering_cache_read_tokens_n?: number;

  metering_usd?: MeteringUsd;
};

type ChatResponseChoice = {
  choices: ChatChoice[];
  created: number;
  model: string;
  id?: string;
  usage?: Usage | null;
  refact_agent_request_available?: null | number;
  refact_agent_max_request_num?: number;
} & CostInfo;

export function isChatResponseChoice(
  res: ChatResponse,
): res is ChatResponseChoice {
  if (!("choices" in res)) return false;
  return true;
}

export type CompressionStrength = "absent" | "low" | "medium" | "high";
export type ChatResponse =
  | ChatResponseChoice
  | ChatUserMessageResponse
  | ToolResponse
  | PlainTextResponse;

export function areAllFieldsBoolean(
  json: unknown,
): json is Record<string, boolean> {
  return (
    typeof json === "object" &&
    json !== null &&
    Object.values(json).every((value) => typeof value === "boolean")
  );
}

export type KnowledgeMemoRecord = {
  memid: string;
  tags: string[];
  content: string;
  file_path?: string;
  line_range?: [number, number];
  title?: string;
  created?: string;
  kind?: string;
  score?: number;
};

export type MemoRecord = KnowledgeMemoRecord;

export function isMemoRecord(obj: unknown): obj is MemoRecord {
  if (!obj) return false;
  if (typeof obj !== "object") return false;
  if (!("memid" in obj) || typeof obj.memid !== "string") return false;
  return true;
}

export type KnowledgeGraphNode = {
  id: string;
  node_type: string;
  label: string;
  title?: string;
  content?: string;
  tags?: string[];
  created?: string;
  file_path?: string;
  kind?: string;
};

export type KnowledgeGraphEdge = {
  source: string;
  target: string;
  edge_type: string;
};

export type KnowledgeGraphStats = {
  doc_count: number;
  tag_count: number;
  file_count: number;
  entity_count: number;
  edge_count: number;
  active_docs: number;
  deprecated_docs: number;
  trajectory_count: number;
};

export type KnowledgeGraphResponse = {
  nodes: KnowledgeGraphNode[];
  edges: KnowledgeGraphEdge[];
  stats: KnowledgeGraphStats;
};

export type RelinkMemoriesResponse = {
  docs_scanned: number;
  docs_updated: number;
  links_added: number;
};

export type CodeIntelDetail = {
  detail: string;
};

export type CodeIntelResponse<T> = T | CodeIntelDetail;

export type CodeIntelIndexState = {
  queued: number;
  cross_file_edges: number;
  cross_file_ready: boolean;
  dirty_paths?: number;
  pending_refs?: number;
};

export type CodeIntelScoreEntry = {
  symbol: string;
  path: string;
  score: number;
};

export type CodeIntelFileScoreEntry = {
  path: string;
  score: number;
};

export type CodeIntelFileCentrality = {
  top_pagerank: CodeIntelFileScoreEntry[];
  top_betweenness: CodeIntelFileScoreEntry[];
};

export type CodeIntelCounts = {
  nodes: number;
  edges: number;
  files: number;
};

export type CodeIntelOverview = {
  counts: CodeIntelCounts;
  index_state: CodeIntelIndexState;
  scc_count: number;
  largest_scc: number;
  component_count: number;
  top_pagerank: CodeIntelScoreEntry[];
  top_betweenness: CodeIntelScoreEntry[];
  file_centrality: CodeIntelFileCentrality;
  community_count: number;
  dead_code_count: number;
};

export type CodeIntelGraphNode = {
  id: number;
  name: string;
  path: string;
  kind?: string;
};

export type CodeIntelGraphEdge = {
  source: number;
  target: number;
  kind: string;
};

export type CodeIntelGraph = {
  index_state: CodeIntelIndexState;
  nodes: CodeIntelGraphNode[];
  edges: CodeIntelGraphEdge[];
};

export type CodeIntelCommunity = {
  id: number;
  label: string;
  member_count: number;
  cohesion: number;
  index_state?: CodeIntelIndexState;
};

export type CodeIntelDeadSymbol = {
  name: string;
  path: string;
  line?: number;
  reason: string;
  confidence: number;
  git_recency?: string;
  incoming_edges?: number;
};

export type CodeIntelDeadCodeReport = {
  entries: CodeIntelDeadSymbol[];
  index_state: CodeIntelIndexState;
  partial: boolean;
  warning?: string | null;
};

export type CodeIntelCodeHealthSeverity =
  | "Low"
  | "Medium"
  | "High"
  | "Critical";

export type CodeIntelCodeHealthDimension =
  | "Defect"
  | "Maintainability"
  | "Performance";

export type CodeIntelHealthAggregate = {
  file_count: number;
  function_count: number;
  avg_score: number;
  grade: string;
  max_complexity: number;
  avg_maintainability: number;
  avg_maintainability_index?: number;
  avg_maintainability_signal?: number;
  avg_duplication_pct: number;
  biomarker_count: number;
  refactoring_count: number;
};

export type CodeIntelHealthFunction = {
  name: string;
  line1: number;
  complexity: number;
  nesting: number;
  loc: number;
  maintainability: number;
  maintainability_index?: number;
};

export type CodeIntelHealthFinding = {
  biomarker: string;
  category: string;
  dimension: CodeIntelCodeHealthDimension;
  severity: CodeIntelCodeHealthSeverity;
  line: number;
  detail: string;
  hot_path?: boolean;
};

export type CodeIntelHealthImpactContributor = CodeIntelHealthFinding & {
  deduction: number;
  capped: boolean;
};

export type CodeIntelRefactoringKind =
  | "ExtractMethod"
  | "ExtractClass"
  | "ExtractHelper"
  | "MoveMethod"
  | "BreakCycle"
  | "SplitFile";

export type CodeIntelRefactoring = {
  kind: CodeIntelRefactoringKind;
  target: string;
  line: number;
  rationale: string;
  impact: number;
  effort: string;
};

export type CodeIntelHealthFile = {
  path: string;
  lang: string;
  score: number;
  grade: string;
  complexity: number;
  maintainability: number;
  maintainability_index?: number;
  maintainability_signal?: number;
  max_complexity: number;
  avg_maintainability: number;
  function_count: number;
  duplication_pct: number;
  dry_violation: boolean;
  defect_score: number;
  maintainability_score: number;
  performance_score: number;
  biomarker_count: number;
  refactoring_count: number;
  functions: CodeIntelHealthFunction[];
  findings: CodeIntelHealthFinding[];
  health_impact?: CodeIntelHealthImpactContributor[];
  cache_hit?: boolean;
  refactorings: CodeIntelRefactoring[];
};

export type CodeIntelHealth = {
  index_state: CodeIntelIndexState;
  aggregate: CodeIntelHealthAggregate;
  files: CodeIntelHealthFile[];
};

export type CodeIntelGitHotspot = {
  path: string;
  churn: number;
  risk: number;
  churn_risk: number;
  churn_percentile: number;
  temporal_score: number;
  change_entropy: number;
  change_entropy_pct: number;
  bus_factor: number;
  ownership_risk: boolean;
  knowledge_loss: boolean;
};

export type CodeIntelGitOwner = {
  author: string;
  commits: number;
  share: number;
};

export type CodeIntelGitOwnership = {
  path: string;
  top_owner: string;
  top_owner_share: number;
  bus_factor: number;
  owner_count: number;
  ownership_risk: boolean;
  knowledge_loss: boolean;
  owners: CodeIntelGitOwner[];
};

export type CodeIntelGitCoChange = {
  path_a: string;
  path_b: string;
  count: number;
};

export type CodeIntelGitCoupling = {
  a: string;
  b: string;
  strength: number;
  co_changes: number;
};

export type CodeIntelGitReviewer = {
  author: string;
  score: number;
};

export type CodeIntelRecentCommitRisk = {
  sha: string;
  summary: string;
  risk: number;
  top_factor_names: string[];
};

export type CodeIntelGitRisk = {
  commits_analyzed: number;
  agent_authored_pct: number;
  hotspots: CodeIntelGitHotspot[];
  ownership: CodeIntelGitOwnership[];
  co_change: CodeIntelGitCoChange[];
  coupling: CodeIntelGitCoupling[];
  reviewers: CodeIntelGitReviewer[];
  findings?: CodeIntelHealthFinding[];
  recent_commit_risks: CodeIntelRecentCommitRisk[];
};

export type CodeIntelDuplicationAggregate = {
  file_count: number;
  clone_pair_count: number;
  duplication_pct: number;
  duplication_percent: number;
};

export type CodeIntelDuplicationClone = {
  path_a: string;
  path_b: string;
  line_a: number;
  line_b: number;
  a_start_line: number;
  a_end_line: number;
  b_start_line: number;
  b_end_line: number;
  lines: number;
  token_len: number;
  co_change: number;
};

export type CodeIntelDuplicationFinding = {
  path: string;
  biomarker: string;
  category: string;
  dimension: CodeIntelCodeHealthDimension;
  severity: CodeIntelCodeHealthSeverity;
  line: number;
  detail: string;
};

export type CodeIntelDuplication = {
  aggregate: CodeIntelDuplicationAggregate;
  clones: CodeIntelDuplicationClone[];
  dry_violations: CodeIntelDuplicationFinding[];
  test_smells: CodeIntelDuplicationFinding[];
};

export type BlastImpactKind = "behavioral" | "structural";

export type BlastImpact = {
  path: string;
  symbol: string;
  distance: number;
  via: string;
  kind: BlastImpactKind;
};

export type BlastSuggestedReviewer = {
  author: string;
  score: number;
};

export type BlastReport = {
  changed_files: string[];
  directly_impacted: BlastImpact[];
  transitively_impacted: BlastImpact[];
  impacted_file_count: number;
  risk_score: number;
  suggested_reviewers?: BlastSuggestedReviewer[];
  index_state?: CodeIntelIndexState;
  partial?: boolean;
  warning?: string;
};

export type Severity = "Low" | "Medium" | "High" | "Critical";

export type SecurityFinding = {
  rule: string;
  severity: Severity;
  line: number;
  snippet: string;
};

export type CodeGraphState = "turned_off" | "indexing" | "working" | "error";

export type CodeGraphCounts = {
  nodes: number;
  edges: number;
  files: number;
  fts_docs: number;
};

export type CodeGraphStatus = {
  counts: CodeGraphCounts;
  queued: number;
  state: CodeGraphState;
  error: string;
};

export type RagStatus = {
  ast: Record<string, unknown> | null;
  ast_alive: string;
  codegraph: CodeGraphStatus | null;
  codegraph_alive: string;
  codegraph_error: string;
};

export function isCodeGraphState(value: unknown): value is CodeGraphState {
  return (
    value === "turned_off" ||
    value === "indexing" ||
    value === "working" ||
    value === "error"
  );
}

export function isCodeGraphCounts(value: unknown): value is CodeGraphCounts {
  if (!isRecord(value)) return false;
  return (
    typeof value.nodes === "number" &&
    typeof value.edges === "number" &&
    typeof value.files === "number" &&
    typeof value.fts_docs === "number"
  );
}

export function isCodeGraphStatus(value: unknown): value is CodeGraphStatus {
  if (!isRecord(value)) return false;
  return (
    isCodeGraphCounts(value.counts) &&
    typeof value.queued === "number" &&
    isCodeGraphState(value.state) &&
    typeof value.error === "string"
  );
}

export function isRagStatus(value: unknown): value is RagStatus {
  if (!isRecord(value)) return false;
  return (
    (value.ast === null || isRecord(value.ast)) &&
    typeof value.ast_alive === "string" &&
    (value.codegraph === null || isCodeGraphStatus(value.codegraph)) &&
    typeof value.codegraph_alive === "string" &&
    typeof value.codegraph_error === "string"
  );
}
export function isMCPArgumentsArray(json: unknown): json is MCPArgs {
  if (!json) return false;
  if (typeof json !== "object") return false;
  if (!Array.isArray(json)) return false;
  if (!json.every((arg) => typeof arg === "string")) return false;
  return true;
}

export function isMCPEnvironmentsDict(json: unknown): json is MCPEnvs {
  if (!json) return false;
  if (typeof json !== "object") return false;
  if (Array.isArray(json)) return false;

  return Object.values(json).every((value) => typeof value === "string");
}

export function isDictionary(json: unknown): json is Record<string, string> {
  if (!json) return false;
  if (typeof json !== "object") return false;
  if (Array.isArray(json)) return false;

  return Object.values(json).every((value) => typeof value === "string");
}

export type SuccessResponse = { success: true };

export function isSuccess(data: unknown): data is SuccessResponse {
  return (
    typeof data === "object" &&
    data !== null &&
    "success" in data &&
    typeof data.success === "boolean" &&
    data.success
  );
}

export type BuddyPulsePreference = {
  statement: string;
  confidence: number;
  last_updated: string;
};

export type BuddyPulseLesson = {
  title: string;
  preview: string;
  tags: string[];
  updated: string;
};

export type BuddyPulseFriction = {
  top_error_types: { type: string; count: number }[];
  stuck_tasks: number;
};

export type BuddyPulseReport = {
  workflow_id: string;
  title: string;
  preview: string;
  chat_id: string;
};

export type BuddyPulseActivity = {
  grouped: { type: string; count: number; details?: string[] }[];
  time_of_day_pattern: string;
};

export type BuddyPulsePayload = {
  preferences: BuddyPulsePreference[];
  lessons: BuddyPulseLesson[];
  friction: BuddyPulseFriction;
  recent_reports: BuddyPulseReport[];
  user_activity: BuddyPulseActivity;
  generated_at: string;
};

export function isBuddyPulsePayload(
  value: unknown,
): value is BuddyPulsePayload {
  if (typeof value !== "object" || value === null) return false;
  const v = value as Record<string, unknown>;
  return (
    Array.isArray(v.preferences) &&
    Array.isArray(v.lessons) &&
    typeof v.friction === "object" &&
    Array.isArray(v.recent_reports) &&
    typeof v.user_activity === "object" &&
    typeof v.generated_at === "string"
  );
}

type PythonNativeToolResult = {
  tool_call_id: string;
  name: string;
  arguments: string;
  content: ToolMessage["content"];
  extra: ToolMessage["extra"] | null;
  tool_failed: boolean | null;
};

type PythonChangedFile = Pick<DiffChunk, "file_name" | "file_action"> & {
  file_name_rename: string | null;
};

export type PythonCallRecord = {
  seq: number;
  call_id: string;
  tool: string;
  args_preview: string;
  status: "running" | "ok" | "failed" | "denied" | "cancelled" | "unknown";
  summary: string;
  started_at_ms: number;
  duration_ms: number | null;
  approval:
    | "unknown"
    | "not_needed"
    | "auto"
    | "allowed"
    | "allowed_for_chat"
    | "allowed_for_run"
    | "denied"
    | "cancelled";
  diffs: unknown[];
  changed_files?: PythonChangedFile[];
  native?: PythonNativeToolResult;
  /** Optional 1-based line of the call expression in this run's code. */
  line?: number;
  /** Optional count of Unicode characters before the callee name on that line. */
  col?: number;
  /** Model calls (`tool: "llm"`): the model that answered. */
  model?: string;
  /** Model calls: prompt tokens. */
  tokens_in?: number;
  /** Model calls: completion tokens. */
  tokens_out?: number;
};

export type PythonDisplayCell = string | number | boolean | null;

/** A table, chart or markdown block a script showed; any other kind is generic. */
export type PythonDisplay = {
  index: number;
  kind: string;
  title?: string;
  columns?: string[];
  rows?: PythonDisplayCell[][];
  rows_total?: number;
  truncated: boolean;
  x?: string;
  y?: string[];
  text?: string;
  path: string;
};

export type PythonLlmTotals = {
  calls: number;
  input_tokens: number;
  output_tokens: number;
  models: string[];
};

export type PythonRunUpdate =
  | { kind: "started"; background: boolean }
  | { kind: "call_started" | "call_finished"; record: PythonCallRecord }
  | { kind: "stdout"; text: string }
  | { kind: "detached" }
  | { kind: "display"; display: PythonDisplay }
  | { kind: "finished"; status: string };

export type PythonApprovalDecisionKind =
  | "allow_once"
  | "allow_for_run"
  | "allow_for_chat"
  | "deny"
  | "stop";

export type PythonApprovalRequest = {
  request_id: string;
  tool_call_id: string;
  run_id: string;
  call_id: string;
  tool_name: string;
  args_preview: string;
  command: string | null;
  rule: string;
  editing_tool: boolean;
  /** True for a change that needs the user's own approval every time (no run or chat permits). */
  needs_person?: boolean;
  created_at_ms: number;
  /** Present when a script asks to change the engine itself. */
  engine?: PythonEngineRequest;
};

/** One value a script reads or changes in the engine; JSON values, each bounded. */
export type PythonEngineItem = {
  label: string;
  /** Absent: was not set. */
  old?: unknown;
  /** Absent: removed. */
  new?: unknown;
  truncated?: boolean;
};

export type PythonEngineClass = "change" | "risky" | "destructive";

export type PythonEngineRequest = {
  function: string;
  /** Unknown classes from a newer engine read as "risky". */
  class: PythonEngineClass;
  title: string;
  items: PythonEngineItem[];
  scope?: string;
  warning?: string;
  /** Entries the GUI could not read at all (`items` was not a list). */
  items_dropped?: number;
};

export type PythonEngineChange = {
  seq: number;
  function: string;
  class: PythonEngineClass;
  title: string;
  items: PythonEngineItem[];
  scope?: string;
  at_ms: number;
  /** "unknown": the engine started the change but could not confirm it finished. Absent: applied. */
  outcome?: "unknown";
};

export type PythonRunSnapshot = {
  tool_call_id: string;
  run_id: string;
  status: "running" | "background";
  started_at_ms: number;
  calls: PythonCallRecord[];
  stdout_tail: string;
  displays?: PythonDisplay[];
};

export type PythonRunExtra = {
  schema: 1;
  run_id: string;
  /** `unknown` stands for a status from a newer engine. */
  status:
    | "completed"
    | "failed"
    | "cancelled"
    | "timed_out"
    | "limit_exceeded"
    | "unknown";
  background: boolean;
  started_at_ms: number;
  finished_at_ms: number;
  workspace_dir: string;
  run_dir: string;
  calls: PythonCallRecord[];
  calls_total: number;
  calls_truncated: boolean;
  stdout_preview: string;
  stdout_bytes: number;
  result_preview: string;
  result_bytes: number;
  error: {
    type: string;
    message: string;
    traceback: string;
    /** Optional 1-based failing line in this run's code. */
    line?: number;
    /** Optional one line of advice for this error. */
    hint?: string;
  } | null;
  /** Optional one-sentence description of what the script does. */
  description?: string;
  /** Optional first non-empty line of the code. */
  code_preview?: string;
  files_read: string[];
  files_written: { path: string; bytes: number; diffs: unknown[] }[];
  changed_files?: PythonChangedFile[];
  artifacts: { path: string; bytes: number }[];
  state: {
    restored: boolean;
    reset_reason: string | null;
    persisted: boolean;
    bytes: number;
    /** Optional engine note on the session state after this run. */
    note?: string;
    /** Optional: why this run's state was not saved, and where variables come from. */
    not_saved?: string;
    /** Optional engine notes on the session (fork, eviction, refused save, unreadable state). */
    notes?: string[];
  };
  /** Optional displays the script showed, at most 12. */
  displays?: PythonDisplay[];
  displays_total?: number;
  displays_truncated?: boolean;
  /** Optional totals of the run's model calls. */
  llm?: PythonLlmTotals;
  /** Optional engine changes the script applied (at most 50). */
  engine_changes?: PythonEngineChange[];
  engine_changes_total?: number;
  /** Optional: the value of the script's last expression was cut by the engine. */
  result_truncated?: boolean;
  /** Optional: the chat's scripts could write files only under ARTIFACTS_DIR. */
  read_only?: true;
};

function isPythonNumber(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
}

function optionalPythonNumber(value: unknown): boolean {
  return value === undefined || isPythonNumber(value);
}

const PYTHON_OPTIONAL_NUMBERS = new Set([
  "line",
  "col",
  "tokens_in",
  "tokens_out",
]);

function isDisplayCell(value: unknown): value is PythonDisplayCell {
  return (
    value === null ||
    typeof value === "string" ||
    typeof value === "boolean" ||
    (typeof value === "number" && Number.isFinite(value))
  );
}

const isStringList = (value: unknown): value is string[] =>
  Array.isArray(value) &&
  value.every((item: unknown) => typeof item === "string");

/**
 * Tolerant reading of one display: the index, kind and path are required;
 * optional fields with an unexpected value are dropped; a cell that is not a
 * plain value becomes null.
 */
export function normalizePythonDisplay(
  value: unknown,
): PythonDisplay | undefined {
  if (
    !isRecord(value) ||
    !isPythonNumber(value.index) ||
    value.index < 1 ||
    typeof value.kind !== "string" ||
    typeof value.path !== "string"
  )
    return undefined;
  const display: PythonDisplay = {
    index: value.index,
    kind: value.kind,
    truncated: value.truncated === true,
    path: value.path,
  };
  if (typeof value.title === "string") display.title = value.title;
  if (isStringList(value.columns)) display.columns = value.columns;
  if (Array.isArray(value.rows) && value.rows.every(Array.isArray))
    display.rows = (value.rows as unknown[][]).map((row) =>
      row.map((cell) => (isDisplayCell(cell) ? cell : null)),
    );
  if (isPythonNumber(value.rows_total)) display.rows_total = value.rows_total;
  if (typeof value.x === "string") display.x = value.x;
  if (isStringList(value.y)) display.y = value.y;
  if (typeof value.text === "string") display.text = value.text;
  return display;
}

/** Valid displays in index order, one per index. */
export function normalizePythonDisplays(value: unknown): PythonDisplay[] {
  if (!Array.isArray(value)) return [];
  const byIndex = new Map<number, PythonDisplay>();
  for (const item of value) {
    const display = normalizePythonDisplay(item);
    if (display && !byIndex.has(display.index))
      byIndex.set(display.index, display);
  }
  return [...byIndex.values()].sort((a, b) => a.index - b.index);
}

function normalizeLlmTotals(value: unknown): PythonLlmTotals | undefined {
  if (
    !isRecord(value) ||
    !isPythonNumber(value.calls) ||
    !isPythonNumber(value.input_tokens) ||
    !isPythonNumber(value.output_tokens)
  )
    return undefined;
  return {
    calls: value.calls,
    input_tokens: value.input_tokens,
    output_tokens: value.output_tokens,
    models: isStringList(value.models) ? value.models : [],
  };
}

/** Optional fields of `extra.python`, invalid ones left out. */
function pythonExtraAdditions(value: Record<string, unknown>) {
  const additions: Partial<PythonRunExtra> = {};
  if (Array.isArray(value.changed_files))
    additions.changed_files = value.changed_files.filter(isPythonChangedFile);
  if (value.displays !== undefined) {
    const displays = normalizePythonDisplays(value.displays);
    if (displays.length > 0) additions.displays = displays;
  }
  if (isPythonNumber(value.displays_total))
    additions.displays_total = value.displays_total;
  if (typeof value.displays_truncated === "boolean")
    additions.displays_truncated = value.displays_truncated;
  const llm = normalizeLlmTotals(value.llm);
  if (llm) additions.llm = llm;
  if (value.engine_changes !== undefined) {
    const changes = normalizeEngineChanges(value.engine_changes);
    if (changes.length > 0) additions.engine_changes = changes;
  }
  if (isPythonNumber(value.engine_changes_total))
    additions.engine_changes_total = value.engine_changes_total;
  if (value.result_truncated === true) additions.result_truncated = true;
  if (value.read_only === true) additions.read_only = true;
  return additions;
}

const PYTHON_EXTRA_ADDITIONS = [
  "changed_files",
  "displays",
  "displays_total",
  "displays_truncated",
  "llm",
  "engine_changes",
  "engine_changes_total",
  "result_truncated",
  "read_only",
];

/** State notes the engine sends as `null` when it has none. */
const PYTHON_STATE_NOTES = ["note", "not_saved", "notes"];

function withoutNullStateNotes(state: Record<string, unknown>) {
  return Object.fromEntries(
    Object.entries(state).filter(
      ([key, item]) => !(PYTHON_STATE_NOTES.includes(key) && item === null),
    ),
  );
}

/** Drops optional newer-engine fields whose value has an unexpected type. */
function withoutInvalidOptionals(
  value: Record<string, unknown>,
  keys: readonly string[],
): Record<string, unknown> {
  return Object.fromEntries(
    Object.entries(value).filter(([key, item]) => {
      if (!keys.includes(key) || item === undefined) return true;
      return PYTHON_OPTIONAL_NUMBERS.has(key)
        ? isPythonNumber(item)
        : typeof item === "string";
    }),
  );
}

function isPythonNativeToolResult(
  value: unknown,
): value is PythonNativeToolResult {
  return (
    isRecord(value) &&
    typeof value.tool_call_id === "string" &&
    typeof value.name === "string" &&
    typeof value.arguments === "string" &&
    (typeof value.content === "string" || isToolContent(value.content)) &&
    (value.extra === null || isRecord(value.extra)) &&
    (value.tool_failed === null || typeof value.tool_failed === "boolean")
  );
}

function isPythonChangedFile(value: unknown): value is PythonChangedFile {
  return (
    isRecord(value) &&
    typeof value.file_name === "string" &&
    value.file_name.length > 0 &&
    typeof value.file_action === "string" &&
    value.file_action.length > 0 &&
    (value.file_name_rename === null ||
      typeof value.file_name_rename === "string")
  );
}

export function isPythonCallRecord(value: unknown): value is PythonCallRecord {
  if (!isRecord(value)) return false;
  return (
    isPythonNumber(value.seq) &&
    ["call_id", "tool", "args_preview", "summary"].every(
      (key) => typeof value[key] === "string",
    ) &&
    ["running", "ok", "failed", "denied", "cancelled", "unknown"].includes(
      String(value.status),
    ) &&
    isPythonNumber(value.started_at_ms) &&
    (value.duration_ms === null || isPythonNumber(value.duration_ms)) &&
    [
      "unknown",
      "not_needed",
      "auto",
      "allowed",
      "allowed_for_chat",
      "allowed_for_run",
      "denied",
      "cancelled",
    ].includes(String(value.approval)) &&
    Array.isArray(value.diffs) &&
    (value.changed_files === undefined ||
      (Array.isArray(value.changed_files) &&
        value.changed_files.every(isPythonChangedFile))) &&
    (value.native === undefined ||
      (isPythonNativeToolResult(value.native) &&
        value.native.tool_call_id === value.call_id &&
        value.native.name === value.tool)) &&
    optionalPythonNumber(value.line) &&
    optionalPythonNumber(value.col) &&
    (value.model === undefined || typeof value.model === "string") &&
    optionalPythonNumber(value.tokens_in) &&
    optionalPythonNumber(value.tokens_out)
  );
}

export function isPythonRunUpdate(value: unknown): value is PythonRunUpdate {
  if (!isRecord(value)) return false;
  switch (value.kind) {
    case "started":
      return typeof value.background === "boolean";
    case "call_started":
    case "call_finished":
      return isPythonCallRecord(value.record);
    case "stdout":
      return typeof value.text === "string";
    case "detached":
      return true;
    case "display":
      return normalizePythonDisplay(value.display) !== undefined;
    case "finished":
      return typeof value.status === "string";
    default:
      return false;
  }
}

export function isPythonApprovalDecisionKind(
  value: unknown,
): value is PythonApprovalDecisionKind {
  return (
    value === "allow_once" ||
    value === "allow_for_run" ||
    value === "allow_for_chat" ||
    value === "deny" ||
    value === "stop"
  );
}

export function isPythonApprovalRequest(
  value: unknown,
): value is PythonApprovalRequest {
  return (
    isRecord(value) &&
    [
      "request_id",
      "tool_call_id",
      "run_id",
      "call_id",
      "tool_name",
      "args_preview",
      "rule",
    ].every((key) => typeof value[key] === "string") &&
    (value.command === null || typeof value.command === "string") &&
    typeof value.editing_tool === "boolean" &&
    (value.needs_person === undefined ||
      typeof value.needs_person === "boolean") &&
    isPythonNumber(value.created_at_ms) &&
    (value.engine === undefined ||
      normalizeEngineRequest(value.engine) !== undefined)
  );
}

export const ENGINE_TOOL_PREFIX = "engine.";
export const UNREADABLE_ENGINE_WARNING =
  "The details of this engine change could not be read. Deny it unless you know what the script is changing.";

/**
 * An approval request read tolerantly. A request for an `engine.*` tool, or
 * one whose `engine` part is unreadable, is never shown as an ordinary tool
 * request: it becomes a risky engine request without items.
 */
export function normalizePythonApprovalRequest(
  value: unknown,
): PythonApprovalRequest | undefined {
  if (!isRecord(value)) return undefined;
  const { engine, needs_person, ...fields } = value;
  const rest = needs_person === true ? { ...fields, needs_person } : fields;
  const normalized =
    engine === undefined ? undefined : normalizeEngineRequest(engine);
  const toolName = typeof rest.tool_name === "string" ? rest.tool_name : "";
  const engineLike =
    engine !== undefined || toolName.startsWith(ENGINE_TOOL_PREFIX);
  const fallback: PythonEngineRequest = {
    function: toolName.startsWith(ENGINE_TOOL_PREFIX)
      ? toolName.slice(ENGINE_TOOL_PREFIX.length)
      : toolName,
    class: "risky",
    title: "change the engine",
    items: [],
    warning: UNREADABLE_ENGINE_WARNING,
  };
  const candidate = engineLike
    ? { ...rest, engine: normalized ?? fallback }
    : rest;
  return isPythonApprovalRequest(candidate) ? candidate : undefined;
}

const ENGINE_CLASSES: readonly string[] = ["change", "risky", "destructive"];

function engineClass(value: unknown): PythonEngineClass {
  return typeof value === "string" && ENGINE_CLASSES.includes(value)
    ? (value as PythonEngineClass)
    : "risky";
}

export const UNNAMED_ENGINE_ITEM = "(unnamed)";

/** Every entry the engine sent is kept; one without a usable label is "(unnamed)". */
function normalizeEngineItems(value: unknown): PythonEngineItem[] {
  if (!Array.isArray(value)) return [];
  return value.map((item: unknown) => {
    if (!isRecord(item)) return { label: UNNAMED_ENGINE_ITEM, new: item };
    const label =
      typeof item.label === "string" && item.label.trim()
        ? item.label
        : UNNAMED_ENGINE_ITEM;
    const result: PythonEngineItem = { label };
    if ("old" in item && item.old !== undefined) result.old = item.old;
    if ("new" in item && item.new !== undefined) result.new = item.new;
    if (item.truncated === true) result.truncated = true;
    return result;
  });
}

/** Tolerant reading: function and title are required; a missing class reads as risky. */
export function normalizeEngineRequest(
  value: unknown,
): PythonEngineRequest | undefined {
  if (
    !isRecord(value) ||
    typeof value.function !== "string" ||
    typeof value.title !== "string"
  )
    return undefined;
  const request: PythonEngineRequest = {
    function: value.function,
    class: engineClass(value.class),
    title: value.title,
    items: normalizeEngineItems(value.items),
  };
  if (value.items !== undefined && !Array.isArray(value.items))
    request.items_dropped = 1;
  if (typeof value.scope === "string" && value.scope.trim())
    request.scope = value.scope;
  if (typeof value.warning === "string" && value.warning.trim())
    request.warning = value.warning;
  return request;
}

function normalizeEngineChange(value: unknown): PythonEngineChange | undefined {
  if (
    !isRecord(value) ||
    !isPythonNumber(value.seq) ||
    !isPythonNumber(value.at_ms)
  )
    return undefined;
  const request = normalizeEngineRequest(value);
  if (!request) return undefined;
  const change: PythonEngineChange = {
    seq: value.seq,
    function: request.function,
    class: request.class,
    title: request.title,
    items: request.items,
    at_ms: value.at_ms,
  };
  if (request.scope) change.scope = request.scope;
  if (value.outcome === "unknown") change.outcome = "unknown";
  return change;
}

export function normalizeEngineChanges(value: unknown): PythonEngineChange[] {
  if (!Array.isArray(value)) return [];
  return value.flatMap((item: unknown) => {
    const change = normalizeEngineChange(item);
    return change ? [change] : [];
  });
}

export function isPythonRunSnapshot(
  value: unknown,
): value is PythonRunSnapshot {
  return (
    isRecord(value) &&
    typeof value.tool_call_id === "string" &&
    typeof value.run_id === "string" &&
    (value.status === "running" || value.status === "background") &&
    isPythonNumber(value.started_at_ms) &&
    Array.isArray(value.calls) &&
    value.calls.every(isPythonCallRecord) &&
    typeof value.stdout_tail === "string" &&
    (value.displays === undefined ||
      (Array.isArray(value.displays) &&
        value.displays.every(
          (item: unknown) => normalizePythonDisplay(item) !== undefined,
        )))
  );
}

const PYTHON_RUN_STATUSES = [
  "completed",
  "failed",
  "cancelled",
  "timed_out",
  "limit_exceeded",
];

/**
 * Forward-compatible reading of stored `extra.python`: unknown enum values
 * (run status, call status, approval) become `unknown`; malformed structural
 * fields still fail closed. Callers that render the value must use the
 * returned copy, not the raw input.
 */
/**
 * Results per input object. Store messages are immutable, so selectors that
 * run on every store update (the activity rail, run pruning) normalise each
 * stored metadata object once instead of rebuilding its calls, displays and
 * engine changes each time.
 */
const normalizedRunExtras = new WeakMap<object, PythonRunExtra | null>();

export function normalizePythonRunExtra(
  value: unknown,
): PythonRunExtra | undefined {
  if (!isRecord(value)) return undefined;
  const cached = normalizedRunExtras.get(value);
  if (cached !== undefined) return cached ?? undefined;
  const result = normalizeRunExtraUncached(value);
  normalizedRunExtras.set(value, result ?? null);
  return result;
}

function normalizeRunExtraUncached(
  value: Record<string, unknown>,
): PythonRunExtra | undefined {
  if (!isRecord(value.state) || !Array.isArray(value.calls)) return undefined;
  const calls: PythonCallRecord[] = [];
  for (const item of value.calls) {
    const call = normalizePythonCallRecord(item);
    if (!call) return undefined;
    calls.push(call);
  }
  const base = Object.fromEntries(
    Object.entries(
      withoutInvalidOptionals(value, ["description", "code_preview"]),
    ).filter(([key]) => !PYTHON_EXTRA_ADDITIONS.includes(key)),
  );
  const candidate = {
    ...base,
    ...pythonExtraAdditions(value),
    state: withoutNullStateNotes(value.state),
    error: isRecord(value.error)
      ? withoutInvalidOptionals(value.error, ["line", "hint"])
      : value.error,
    status:
      typeof value.status === "string" &&
      PYTHON_RUN_STATUSES.includes(value.status)
        ? value.status
        : "unknown",
    calls,
  };
  if (typeof value.status !== "string") return undefined;
  return isPythonRunExtraShape(candidate) ? candidate : undefined;
}

export function isPythonRunExtra(value: unknown): value is PythonRunExtra {
  return normalizePythonRunExtra(value) !== undefined;
}

function isPythonRunExtraShape(value: unknown): value is PythonRunExtra {
  if (!isRecord(value) || !isRecord(value.state)) return false;
  const error = value.error;
  const state = value.state;
  const file = (item: unknown) =>
    isRecord(item) &&
    typeof item.path === "string" &&
    isPythonNumber(item.bytes);
  return (
    value.schema === 1 &&
    [
      "run_id",
      "workspace_dir",
      "run_dir",
      "stdout_preview",
      "result_preview",
    ].every((key) => typeof value[key] === "string") &&
    [...PYTHON_RUN_STATUSES, "unknown"].includes(String(value.status)) &&
    typeof value.background === "boolean" &&
    typeof value.calls_truncated === "boolean" &&
    [
      "started_at_ms",
      "finished_at_ms",
      "calls_total",
      "stdout_bytes",
      "result_bytes",
    ].every((key) => isPythonNumber(value[key])) &&
    Array.isArray(value.calls) &&
    value.calls.every(isPythonCallRecord) &&
    (error === null ||
      (isRecord(error) &&
        ["type", "message", "traceback"].every(
          (key) => typeof error[key] === "string",
        ) &&
        optionalPythonNumber(error.line))) &&
    (value.description === undefined ||
      typeof value.description === "string") &&
    (value.code_preview === undefined ||
      typeof value.code_preview === "string") &&
    Array.isArray(value.files_read) &&
    value.files_read.every((item: unknown) => typeof item === "string") &&
    Array.isArray(value.files_written) &&
    value.files_written.every(
      (item: unknown) =>
        file(item) && isRecord(item) && Array.isArray(item.diffs),
    ) &&
    Array.isArray(value.artifacts) &&
    value.artifacts.every(file) &&
    typeof state.restored === "boolean" &&
    typeof state.persisted === "boolean" &&
    (state.reset_reason === null || typeof state.reset_reason === "string") &&
    (state.note === undefined || typeof state.note === "string") &&
    (state.not_saved === undefined || typeof state.not_saved === "string") &&
    (state.notes === undefined ||
      (Array.isArray(state.notes) &&
        state.notes.every((note: unknown) => typeof note === "string"))) &&
    isPythonNumber(state.bytes)
  );
}

/** Forward-compatible event decoding; malformed structural fields still fail closed. */
export function normalizePythonCallRecord(
  value: unknown,
): PythonCallRecord | undefined {
  if (
    !isRecord(value) ||
    typeof value.status !== "string" ||
    typeof value.approval !== "string"
  )
    return undefined;
  const { changed_files, native, ...fields } = value;
  const record = {
    ...withoutInvalidOptionals(fields, [
      "line",
      "col",
      "model",
      "tokens_in",
      "tokens_out",
    ]),
    ...(Array.isArray(changed_files)
      ? { changed_files: changed_files.filter(isPythonChangedFile) }
      : {}),
    ...(isPythonNativeToolResult(native) &&
    native.tool_call_id === fields.call_id &&
    native.name === fields.tool
      ? { native }
      : {}),
    status: ["running", "ok", "failed", "denied", "cancelled"].includes(
      value.status,
    )
      ? value.status
      : "unknown",
    approval: [
      "not_needed",
      "auto",
      "allowed",
      "allowed_for_chat",
      "allowed_for_run",
      "denied",
      "cancelled",
    ].includes(value.approval)
      ? value.approval
      : "unknown",
  };
  return isPythonCallRecord(record) ? record : undefined;
}

export type WebSearchResult = {
  title: string;
  url: string;
  snippet: string;
  source?: string;
  sources?: string[];
  published_date?: string;
  citation_span?: number;
};
