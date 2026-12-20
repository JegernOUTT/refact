import type {
  AssistantMessage,
  BackgroundAgentSummary,
  DiffChunk,
  EventMessage,
  PythonRunExtra,
  ToolCall,
  ToolResult,
  UserMessage,
} from "../../services/refact";
import type { ResultIndex } from "./ArchivedResults";
import { errorRepeatCount } from "../../services/refact/recoveryPresentation";
import { normalizeToolName } from "../../utils/toolNameAliases";
import { isRecord } from "../../utils/isRecord";
import {
  execStateIsLive,
  execStateTranscriptStatus,
  isBusyStatus,
  isExecToolName,
  isProcessStartCall,
  parseProcessArgs,
  resolveExecState,
  type ExecState,
  type ExecToolName,
} from "./ToolCard/execToolModel";
import { extractExecMetadata } from "../../services/refact/types";
import {
  isTerminalToolJob,
  parseToolJobReceipt,
} from "../../services/refact/toolJobs";
import { plannerDeliveryEvent } from "./AgentDialog/agentEventDialog";
import { eventMessageTone } from "./EventRow/eventSubkind";
import { FINAL_REPORT_TOOLS } from "./finalReportLatest";
import { shortText } from "./ToolCard/safeText";
import { callCounts, isModelCall } from "./ToolCard/scriptDisplayHelpers";
import { agentToolExtra } from "./AgentDialog/agentRoute";
import { isAppToolName } from "./ToolCard/appToolModel";
import { isRawTextDocToolCall } from "../Tools/types";
import {
  isAgenticToolName,
  lookupAgenticFamily,
  type AgenticFamily,
} from "../Tools/AgenticTool/agenticFamilies";
import { editToolFilePaths, getDiffStats } from "./ToolCard/DiffBlockStats";
import { normalizeReadPaths } from "./ToolCard/readToolPaths";
import {
  EDIT_TOOLS,
  hasThinkingText,
  type AssistantView,
  type DisplayItem,
  type DisplayItemAssistant,
} from "./ChatContentDisplayItems";
import { agentTranscriptStatus } from "../BackgroundAgentCard/backgroundAgentPresentation";
import {
  deliveryBody,
  isDeliveryTool,
} from "../Tools/AgenticTool/messageReceipt";
import { peerMailOf } from "./PeerMailBubble/peerMail";

type ToolRunCategory =
  | "edit"
  | "run"
  | "script"
  | "read"
  | "search"
  | "browse"
  | "analyze"
  | "agents"
  | "message"
  | "check"
  | "manage"
  | "wait"
  | "processes"
  | "plan"
  | "planRead"
  | "memory"
  | "other"
  | "notice";

const TOOL_RUN_CATEGORY_ORDER: readonly ToolRunCategory[] = [
  "edit",
  "run",
  "script",
  "read",
  "search",
  "browse",
  "analyze",
  "agents",
  "message",
  "check",
  "manage",
  "wait",
  "processes",
  "plan",
  "planRead",
  "memory",
  "other",
  "notice",
];

const RUN_TOOLS: ReadonlySet<ExecToolName> = new Set<ExecToolName>([
  "shell",
  "process_start",
  "exec",
]);

const SEARCH_TOOLS: ReadonlySet<string> = new Set([
  "search_pattern",
  "search_symbol_definition",
  "glob",
  "tree",
  "knowledge",
  "search_trajectories",
  "get_trajectory_context",
]);

const BROWSE_TOOLS: ReadonlySet<string> = new Set([
  "web",
  "web_search",
  "chrome",
  "ui_probe",
  "contrast_audit",
  "visual_diff",
  "mark_elements",
  "image_region",
]);

const ANALYZE_TOOLS: ReadonlySet<string> = new Set([
  "code_health",
  "codegraph_overview",
  "git_risk",
  "pr_blast",
  "dead_code",
  "security_scan",
  "code_map",
  "code_why",
  "code_duplication",
  "design_system",
]);

const NAMED_CATEGORIES: Readonly<Partial<Record<string, ToolRunCategory>>> = {
  mv: "edit",
  python: "script",
  cat: "read",
  subagent: "agents",
  check_agents: "check",
  agent_pulse: "check",
  agent_diff: "check",
  board_discover: "check",
  wait: "wait",
  agent_wait: "wait",
  wait_agents: "wait",
  sleep: "wait",
  tasks_set: "plan",
  pause_goal: "plan",
  snooze_goal: "plan",
  get_goal: "planRead",
  get_plan: "planRead",
  create_knowledge: "memory",
  task_mem_save: "memory",
  agent_peer_grant: "manage",
  schedule: "other",
  pause: "other",
  resume: "other",
  task_board_authority: "other",
};

const FAMILY_CATEGORIES: Readonly<Record<AgenticFamily, ToolRunCategory>> = {
  spawn: "agents",
  message: "message",
  overview: "check",
  inspect: "check",
  control: "manage",
  goal: "plan",
  plan: "plan",
  progress: "other",
  task: "other",
  doc: "other",
  memory: "other",
};

const BREAKER_TOOLS: ReadonlySet<string> = new Set([
  "ask_questions",
  "task_done",
  "agent_finish",
]);

const VERIFIER_REPORT_SUBKIND = "verifier_report";

const MIN_GROUP_STEPS = 2;
const LONG_HISTORY_ROWS = 70;
const LONG_HISTORY_CALLS = 100;

export function isGenuineRequest(message: UserMessage): boolean {
  if (plannerDeliveryEvent(message)) return false;
  if (message.author) return true;
  const job = parseToolJobReceipt(message.extra?.tool_job);
  return !job || !isTerminalToolJob(job.status);
}

function parseArgs(raw: string): Record<string, unknown> {
  try {
    const parsed: unknown = JSON.parse(raw);
    return parsed !== null &&
      typeof parsed === "object" &&
      !Array.isArray(parsed)
      ? (parsed as Record<string, unknown>)
      : {};
  } catch {
    return {};
  }
}

function isSubagentLaunch(call: ToolCall): boolean {
  const name = call.function.name ?? "";
  if (normalizeToolName(name) !== "subagent" || /delegate/iu.test(name)) {
    return false;
  }
  const { action, task } = parseArgs(call.function.arguments);
  const runs =
    action === undefined ||
    action === null ||
    (typeof action === "string" && ["", "run"].includes(action.trim()));
  return runs && typeof task === "string" && task.trim() !== "";
}

function isToolRunBreaker(call: ToolCall): boolean {
  const name = normalizeToolName(call.function.name) ?? "";
  return (
    BREAKER_TOOLS.has(name) ||
    isSubagentLaunch(call) ||
    (isDeliveryTool(name) &&
      deliveryBody(name, parseArgs(call.function.arguments)) !== null)
  );
}

function execCategory(name: ExecToolName, call: ToolCall): ToolRunCategory {
  if (name === "process_wait") return "wait";
  if (name === "shell_service") {
    return isProcessStartCall(name, parseArgs(call.function.arguments))
      ? "run"
      : "processes";
  }
  return RUN_TOOLS.has(name) ? "run" : "processes";
}

function toolRunCategory(call: ToolCall): ToolRunCategory {
  const name = normalizeToolName(call.function.name) ?? "";
  if (EDIT_TOOLS.has(name)) return "edit";
  if (isExecToolName(name)) return execCategory(name, call);
  if (BROWSE_TOOLS.has(name) || name.startsWith("chrome_")) return "browse";
  if (SEARCH_TOOLS.has(name)) return "search";
  if (ANALYZE_TOOLS.has(name)) return "analyze";
  if (name === "agent_lifecycle") {
    const action = parseArgs(call.function.arguments).action;
    return typeof action === "string" && action.trim() === "inspect"
      ? "check"
      : "manage";
  }
  const named = NAMED_CATEGORIES[name];
  if (named) return named;
  const family = lookupAgenticFamily(name)?.family;
  return family ? FAMILY_CATEGORIES[family] : "other";
}

function editedPaths(call: ToolCall, diffs: readonly DiffChunk[]): string[] {
  if (diffs.length > 0) return diffs.map((diff) => diff.file_name);
  if (normalizeToolName(call.function.name) === "mv") {
    const destination = parseArgs(call.function.arguments).destination;
    return typeof destination === "string" && destination ? [destination] : [];
  }
  return editToolFilePaths(call.function.arguments);
}

function readPaths(call: ToolCall): string[] {
  return normalizeReadPaths(parseArgs(call.function.arguments));
}

type ToolRunDiffStats = { added: number; removed: number };

export type ToolRunSummaryPart = {
  category: ToolRunCategory;
  verb: string;
  rest: string;
  stats?: ToolRunDiffStats;
};

type ToolRunSummary = {
  parts: ToolRunSummaryPart[];
  tools?: string;
  count?: string;
  interval: WorkInterval | null;
  failed: number;
  durationMs: number | null;
};

export type ToolRunCallState = {
  failed: boolean;
  busy: boolean;
  python?: PythonRunExtra;
  execution?: { started_at_ms?: number; ended_at_ms?: number | null };
};

export type ToolRunCards = {
  notices: number;
  diffs: readonly DiffChunk[];
};

const NO_CARDS: ToolRunCards = { notices: 0, diffs: [] };

function plural(count: number, one: string, many: string): string {
  return `${count} ${count === 1 ? one : many}`;
}

function uniqueCount(paths: readonly string[], fallback: number): number {
  const unique = new Set(paths.filter(Boolean));
  return unique.size > 0 ? unique.size : fallback;
}

type WorkInterval = { start: number; end: number };

function validStamp(value: unknown): value is number {
  return (
    typeof value === "number" &&
    Number.isSafeInteger(value) &&
    value > 0 &&
    Number.isFinite(new Date(value).getTime())
  );
}

function workInterval(
  calls: readonly ToolCall[],
  states?: ReadonlyMap<ToolCall, ToolRunCallState>,
  members?: readonly DisplayItem[],
): WorkInterval | null {
  let start = Infinity;
  let end = -Infinity;
  const include = (from: unknown, to: unknown) => {
    if (!validStamp(from) || !validStamp(to) || from > to) return;
    start = Math.min(start, from);
    end = Math.max(end, to);
  };
  for (const call of calls) {
    include(call.started_at_ms, call.completed_at_ms);
    const state = states?.get(call);
    const exec = state?.execution;
    if (exec) include(exec.started_at_ms, exec.ended_at_ms);
    const run = state?.python;
    if (!run) continue;
    include(run.started_at_ms, run.finished_at_ms);
    for (const nested of run.calls) {
      if (nested.duration_ms !== null && nested.status !== "running") {
        include(
          nested.started_at_ms,
          nested.started_at_ms + nested.duration_ms,
        );
      }
    }
  }
  for (const member of members ?? []) {
    const metadata =
      member.type === "event"
        ? member.event.payload
        : member.type === "assistant"
          ? member.message.extra
          : undefined;
    if (isRecord(metadata))
      include(
        metadata.started_at_ms,
        metadata.completed_at_ms ??
          metadata.finished_at_ms ??
          metadata.ended_at_ms,
      );
  }
  return Number.isFinite(start) ? { start, end } : null;
}

export function toolRunDurationMs(calls: readonly ToolCall[]): number | null {
  const span = workInterval(calls);
  return span ? span.end - span.start : null;
}

const SECOND_MS = 1000;
const MINUTE_S = 60;
const HOUR_S = 60 * MINUTE_S;

export function formatToolRunDuration(ms: number): string {
  if (ms < SECOND_MS) return `${ms} ms`;
  const secondsRounded = Math.round(ms / 100) / 10;
  if (secondsRounded < MINUTE_S) return `${secondsRounded}s`;
  const totalSeconds = Math.round(ms / SECOND_MS);
  if (totalSeconds < HOUR_S) {
    const minutes = Math.floor(totalSeconds / MINUTE_S);
    const seconds = totalSeconds % MINUTE_S;
    return seconds === 0 ? `${minutes}m` : `${minutes}m ${seconds}s`;
  }
  const hours = Math.floor(totalSeconds / HOUR_S);
  const minutes = Math.floor((totalSeconds % HOUR_S) / MINUTE_S);
  return minutes === 0 ? `${hours}h` : `${hours}h ${minutes}m`;
}

function editPart(
  list: readonly ToolCall[],
  diffsByToolId: Readonly<Record<string, readonly DiffChunk[] | undefined>>,
  cardDiffs: readonly DiffChunk[],
): ToolRunSummaryPart {
  const callDiffs = (call: ToolCall) =>
    call.id ? diffsByToolId[call.id] ?? [] : [];
  const diffs = [...list.flatMap(callDiffs), ...cardDiffs];
  const files = uniqueCount(
    [
      ...list.flatMap((call) => editedPaths(call, callDiffs(call))),
      ...cardDiffs.map((diff) => diff.file_name),
    ],
    list.length + (cardDiffs.length > 0 ? 1 : 0),
  );
  const rest = plural(files, "file", "files");
  const stats = diffs.length > 0 ? getDiffStats(diffs) : null;
  return stats && !stats.limited
    ? {
        category: "edit",
        verb: "Edited",
        rest,
        stats: { added: stats.added, removed: stats.removed },
      }
    : { category: "edit", verb: "Edited", rest };
}

type CountedCategory = Exclude<ToolRunCategory, "edit">;

type CategoryLabel = {
  verb: string;
  noun?: readonly [string, string];
};

const CATEGORY_LABELS: Readonly<Record<CountedCategory, CategoryLabel>> = {
  run: { verb: "Ran", noun: ["command", "commands"] },
  script: { verb: "Ran", noun: ["script", "scripts"] },
  read: { verb: "Read", noun: ["file", "files"] },
  search: { verb: "Searched" },
  browse: { verb: "Browsed" },
  analyze: { verb: "Analyzed code" },
  agents: { verb: "Started", noun: ["agent", "agents"] },
  message: { verb: "Sent", noun: ["message", "messages"] },
  check: { verb: "Checked agents" },
  manage: { verb: "Managed agents" },
  wait: { verb: "Waited" },
  processes: { verb: "Managed processes" },
  plan: { verb: "Updated plan" },
  planRead: { verb: "Checked plan" },
  memory: { verb: "Saved", noun: ["memory", "memories"] },
  other: { verb: "Used", noun: ["other tool", "other tools"] },
  notice: { verb: "Received", noun: ["notice", "notices"] },
};

function categoryCount(
  category: CountedCategory,
  list: readonly ToolCall[],
  cards: ToolRunCards,
): number {
  switch (category) {
    case "read":
      return uniqueCount(list.flatMap(readPaths), list.length);
    case "notice":
      return cards.notices;
    default:
      return list.length;
  }
}

function countedPart(
  category: CountedCategory,
  count: number,
): ToolRunSummaryPart {
  const { verb, noun } = CATEGORY_LABELS[category];
  return {
    category,
    verb,
    rest: noun ? plural(count, noun[0], noun[1]) : `${count}×`,
  };
}

export function summarizeToolRun(
  calls: readonly ToolCall[],
  states: ReadonlyMap<ToolCall, ToolRunCallState>,
  diffsByToolId: Readonly<Record<string, readonly DiffChunk[] | undefined>>,
  cards: ToolRunCards = NO_CARDS,
  group?: DisplayItemToolRun,
): ToolRunSummary {
  const byCategory = new Map<ToolRunCategory, ToolCall[]>();
  for (const call of calls) {
    const category = toolRunCategory(call);
    const list = byCategory.get(category) ?? [];
    list.push(call);
    byCategory.set(category, list);
  }

  const parts: ToolRunSummaryPart[] = [];
  for (const category of TOOL_RUN_CATEGORY_ORDER) {
    const list = byCategory.get(category) ?? [];
    if (category === "edit") {
      if (list.length > 0 || cards.diffs.length > 0) {
        parts.push(editPart(list, diffsByToolId, cards.diffs));
      }
      continue;
    }
    const count = categoryCount(category, list, cards);
    if (count > 0) parts.push(countedPart(category, count));
  }

  const failed =
    calls.filter((call) => states.get(call)?.failed).length +
    (group?.members.reduce((total, item) => {
      if (item.type === "error")
        return (
          total +
          item.errors.reduce((sum, error) => sum + errorRepeatCount(error), 0)
        );
      if (item.type === "deferred" && item.message.role === "error")
        return total + errorRepeatCount(item.message);
      if (
        (item.type === "event" && eventMessageTone(item.event) === "danger") ||
        (item.type === "assistant" && item.message.finish_reason === "error") ||
        (item.type === "tool_job_result" &&
          item.result.message.role === "tool" &&
          item.result.message.tool_failed)
      )
        return total + 1;
      return total;
    }, 0) ?? 0);

  const interval = workInterval(calls, states, group?.members);
  const summary = {
    parts,
    failed,
    interval,
    durationMs: interval ? interval.end - interval.start : null,
  };
  return group ? workRowSummary(summary, group, states) : summary;
}

function workRowSummary(
  summary: ToolRunSummary,
  group: DisplayItemToolRun,
  states: ReadonlyMap<ToolCall, ToolRunCallState>,
): ToolRunSummary {
  const names = new Map<string, number>();
  const record = (name: string | undefined) => {
    const normalized = normalizeToolName(name)?.trim();
    const tool = normalized ? normalized : "tool";
    names.set(tool, (names.get(tool) ?? 0) + 1);
  };
  let calls = 0;
  let models = 0;
  let missing = 0;
  for (const { call } of group.owners) {
    const python = states.get(call)?.python;
    if (
      !python ||
      (!python.calls_total && !python.llm?.calls && !python.calls.length)
    ) {
      record(call.function.name);
      calls++;
      continue;
    }
    const counts = callCounts(
      python.calls,
      python.calls_total,
      python.llm?.calls,
    );
    let known = 0;
    for (const nested of python.calls) {
      if (isModelCall(nested)) continue;
      record(nested.tool);
      known++;
    }
    missing += Math.max(0, counts.tools - known);
    calls += Math.max(known, counts.tools);
    models += counts.models;
  }
  const tools = Array.from(names)
    .sort((a, b) => b[1] - a[1])
    .map(
      ([name, count]) =>
        `${shortText(name).shown}${count > 1 ? ` ×${count}` : ""}`,
    );
  if (missing) tools.push(plural(missing, "other call", "other calls"));
  const count =
    [
      calls > 0 && plural(calls, "call", "calls"),
      models > 0 && plural(models, "model call", "model calls"),
    ]
      .filter(Boolean)
      .join(" · ") || plural(group.members.length, "entry", "entries");
  return { ...summary, count, tools: tools.join(" · ") };
}

function toolRunPartStatsText(stats: ToolRunDiffStats): string {
  return `+${stats.added} −${stats.removed}`;
}

export function toolRunSummaryText(summary: ToolRunSummary): string {
  if (summary.count)
    return [summary.count, summary.tools].filter(Boolean).join(" · ");
  return summary.parts
    .map((part) =>
      [part.verb, part.rest, part.stats && toolRunPartStatsText(part.stats)]
        .filter(Boolean)
        .join(" "),
    )
    .join(" · ");
}

function serverToolFailed(
  blocks: readonly unknown[] | null | undefined,
  callId: string,
): boolean {
  return (blocks ?? []).some(
    (block) =>
      isRecord(block) &&
      typeof block.type === "string" &&
      block.type.endsWith("_tool_result") &&
      block.tool_use_id === callId &&
      isRecord(block.content) &&
      typeof block.content.type === "string" &&
      block.content.type.endsWith("_error"),
  );
}

const SPECIALIZED_TOOL_NAMES: ReadonlySet<string> = new Set([
  "python",
  "cat",
  "tree",
  "search_pattern",
  "search_symbol_definition",
  "glob",
  "subagent",
  "delegate",
  "knowledge",
  "search_trajectories",
  "get_trajectory_context",
  "create_knowledge",
  "activate_skill",
  "web",
  "web_search",
  "mv",
  "rm",
  "add_workspace_folder",
  "tasks_set",
  "check_agents",
  "agent_pulse",
  "agent_diff",
  "doc_list",
  "doc_get",
  "agent_finish",
  "task_done",
  "ask_questions",
  "compress_chat_probe",
  "compress_chat_apply",
  "sleep",
  "chrome",
]);

function rendersAsToolJob(
  call: ToolCall,
  result: ToolResult | undefined,
  threadId: string,
): boolean {
  const job = parseToolJobReceipt(result?.extra?.tool_job);
  return (
    job !== null &&
    job.status === "accepted" &&
    job.chat_id === threadId &&
    job.tool_call_id === call.id &&
    job.tool_name === call.function.name
  );
}

function rendersSpecialized(name: string, call: ToolCall): boolean {
  return (
    SPECIALIZED_TOOL_NAMES.has(name) ||
    isAppToolName(name) ||
    isRawTextDocToolCall({ ...call, function: { ...call.function, name } }) ||
    isAgenticToolName(name) ||
    name.startsWith("openai_")
  );
}

function execRendererName(
  call: ToolCall,
  result: ToolResult | undefined,
  threadId: string,
): ExecToolName | null {
  if (rendersAsToolJob(call, result, threadId)) return null;
  const name = normalizeToolName(call.function.name) ?? "";
  if (isExecToolName(name) && name !== "exec") return name;
  if (rendersSpecialized(name, call)) return null;
  return extractExecMetadata(result?.extra) ? "exec" : null;
}

function terminalNonZeroExit(state: ExecState): boolean {
  const exitCode = state.outcome?.exitCode ?? state.metadata?.exit_code;
  return (
    typeof exitCode === "number" &&
    exitCode !== 0 &&
    !isBusyStatus(state.status)
  );
}

export type BackgroundAgents = Partial<Record<string, BackgroundAgentSummary>>;

export function launchStatus(
  agents: BackgroundAgents,
  result?: {
    background_agent_id?: string;
    extra?: Record<string, unknown> | null;
  },
) {
  const id = result?.background_agent_id ?? result?.extra?.background_agent_id;
  const agent = typeof id === "string" ? agents[id] : undefined;
  return agent ? agentTranscriptStatus(agent, true, false).status : undefined;
}

export function hasFailedDelivery(owner: DisplayItemAssistant, id: string) {
  return (
    owner.jobResultsByToolId[id]?.some(
      ({ message }) => message.role === "tool" && message.tool_failed === true,
    ) === true
  );
}

export function toolRunCallState(
  call: ToolCall,
  owner: AssistantMessage,
  result: ToolResult | undefined,
  foldedEvent: EventMessage | undefined,
  threadId: string,
): ToolRunCallState {
  const serverFailed =
    call.id !== undefined &&
    (owner.server_executed_tools ?? []).some((item) => item.id === call.id) &&
    serverToolFailed(owner.server_content_blocks, call.id);
  const execName = execRendererName(call, result, threadId);
  if (!execName) {
    return {
      failed: serverFailed || result?.tool_failed === true,
      busy: false,
    };
  }
  const state = resolveExecState(
    execName,
    parseProcessArgs(call.function.arguments),
    result,
    foldedEvent,
    false,
  );
  return {
    failed:
      serverFailed ||
      execStateTranscriptStatus(state, false) === "failed" ||
      terminalNonZeroExit(state),
    busy: execStateIsLive(state),
    ...(state.metadata &&
    (state.kind === "start" || execName === "shell" || execName === "exec") &&
    state.metadata.started_at_ms !== undefined
      ? { execution: state.metadata }
      : {}),
  };
}

export function isInterruptedAssistant(message: AssistantMessage): boolean {
  return (
    message.extra?.interrupted === true || message.extra?._ui_only === true
  );
}

type ToolRunOwner = {
  call: ToolCall;
  owner: DisplayItemAssistant;
};

export type DisplayItemToolRun = {
  type: "tool_run";
  merged: boolean;
  key: string;
  messageIndex: number;
  members: readonly DisplayItem[];
  owners: readonly ToolRunOwner[];
  diffsByToolId: Readonly<Record<string, readonly DiffChunk[] | undefined>>;
  cards: ToolRunCards;
};

export type TranscriptDisplayItem = DisplayItem | DisplayItemToolRun;

type Piece = {
  item: DisplayItem;
  work: boolean;
  steps: number;
};

type ToolChunk =
  | { kind: "work"; calls: ToolCall[] }
  | { kind: "breaker"; call: ToolCall };

function hasReasoning(item: DisplayItemAssistant): boolean {
  const message = item.message;
  return (
    Boolean(message.reasoning_content?.trim()) ||
    hasThinkingText(message) ||
    (message.server_content_blocks?.length ?? 0) > 0
  );
}

function toolChunks(item: DisplayItemAssistant): ToolChunk[] {
  const server = item.message.server_executed_tools ?? [];
  const chunks: ToolChunk[] = [];
  let current: ToolCall[] = [];
  const flush = () => {
    if (current.length === 0) return;
    chunks.push({ kind: "work", calls: current });
    current = [];
  };
  for (const call of [...server, ...(item.message.tool_calls ?? [])]) {
    if (
      isToolRunBreaker(call) ||
      (call.id && item.dialogCallIds?.includes(call.id))
    ) {
      flush();
      chunks.push({ kind: "breaker", call });
    } else {
      current.push(call);
    }
  }
  flush();
  return chunks;
}

const EMPTY_VIEW: AssistantView = {
  reasoning: false,
  prose: false,
  sources: false,
  footer: false,
  serverTools: false,
  toolCalls: [],
  activeTools: false,
};

export function pinnedToolRunItem(
  owner: DisplayItemAssistant,
  call: ToolCall,
): DisplayItemAssistant {
  return {
    ...owner,
    key: `${owner.key}:pin:${call.id ?? call.index}`,
    view: { ...EMPTY_VIEW, toolCalls: [call] },
  };
}

function chunkPiece(
  item: DisplayItemAssistant,
  chunk: ToolChunk,
  key: string,
  extra: Partial<AssistantView>,
): Piece {
  const calls = chunk.kind === "work" ? chunk.calls : [chunk.call];
  return {
    item: {
      ...item,
      key,
      view: { ...EMPTY_VIEW, toolCalls: calls, ...extra },
    },
    work: chunk.kind === "work",
    steps: calls.length,
  };
}

function wholePiece(item: DisplayItemAssistant, work: boolean): Piece[] {
  return [{ item, work, steps: 0 }];
}

function buildAssistantPieces(item: DisplayItemAssistant): Piece[] {
  if (hasAssistantIssue(item.message)) return wholePiece(item, false);
  const prose = Boolean(
    typeof item.message.content === "string" && item.message.content.trim(),
  );
  const visible = prose || (item.message.citations?.length ?? 0) > 0;
  const reasoning = hasReasoning(item);
  const chunks = toolChunks(item);
  const pieces: Piece[] = [];

  if (visible) {
    if (reasoning) {
      pieces.push({
        item: {
          ...item,
          key: `${item.key}:pre`,
          view: { ...EMPTY_VIEW, reasoning: true },
        },
        work: true,
        steps: 0,
      });
    }
    pieces.push({
      item: {
        ...item,
        view: {
          ...EMPTY_VIEW,
          prose: true,
          sources: true,
          footer: true,
        },
      },
      work: false,
      steps: 0,
    });
    chunks.forEach((chunk, index) => {
      pieces.push(
        chunkPiece(
          item,
          chunk,
          index === 0 ? `${item.key}:post` : `${item.key}:post:${index}`,
          { activeTools: index === chunks.length - 1 },
        ),
      );
    });
  } else {
    const leadsWithWork = chunks[0]?.kind === "work";
    if (reasoning && !leadsWithWork) {
      pieces.push({
        item: { ...item, view: { ...EMPTY_VIEW, reasoning: true } },
        work: true,
        steps: 0,
      });
    }
    chunks.forEach((chunk, index) => {
      const keyIndex = pieces.length;
      pieces.push(
        chunkPiece(
          item,
          chunk,
          keyIndex === 0 ? item.key : `${item.key}:post:${keyIndex}`,
          {
            reasoning: index === 0 && reasoning && leadsWithWork,
            sources: index === 0,
            footer: index === chunks.length - 1,
            activeTools: index === chunks.length - 1,
          },
        ),
      );
    });
  }

  if (pieces.length === 0) return wholePiece(item, false);
  if (pieces.length === 1) return [{ ...pieces[0], item }];
  return pieces;
}

const piecesCache = new WeakMap<DisplayItemAssistant, Piece[]>();
const pieceSource = new WeakMap<DisplayItem, DisplayItemAssistant>();

function assistantPieces(item: DisplayItemAssistant): Piece[] {
  if (item.view) return [{ item, work: !item.view.prose, steps: 0 }];
  const cached = piecesCache.get(item);
  if (cached) return cached;
  const pieces = buildAssistantPieces(item);
  if (pieces.length > 1) {
    for (const piece of pieces) pieceSource.set(piece.item, item);
  }
  piecesCache.set(item, pieces);
  return pieces;
}

export function readingBoundaryKeys(rows: readonly TranscriptDisplayItem[]) {
  const keys = new Set<string>();
  for (const row of rows) {
    if (row.type === "tool_run" || row.type === "error") continue;
    keys.add(row.key);
    if (row.type === "assistant" && !row.view) {
      for (const { item } of assistantPieces(row)) keys.add(item.key);
    }
  }
  return keys;
}

function isWorkDetail(item: DisplayItem) {
  return (
    item.type === "context_files" ||
    item.type === "error" ||
    (item.type === "deferred" &&
      (item.message.role === "context_file" ||
        item.message.role === "error")) ||
    (item.type === "assistant" &&
      item.message.finish_reason === "error" &&
      !item.isStreaming) ||
    (item.type === "event" &&
      eventMessageTone(item.event) === "danger" &&
      !item.dialog &&
      !peerMailOf(item.event) &&
      item.event.source !== "agents.approval" &&
      item.event.subkind !== VERIFIER_REPORT_SUBKIND)
  );
}

function isWorkCard(item: DisplayItem): boolean {
  switch (item.type) {
    case "event":
      return (
        !isImportantEvent(item) &&
        !item.dialog &&
        peerMailOf(item.event) === null
      );
    case "tool_job_result":
    case "context_files":
    case "diff_group":
    case "summarization":
      return true;
    case "skill_activated":
      // A user-issued slash activation is a receipt, not background work.
      return item.origin !== "slash";
    default:
      return false;
  }
}

function cardPiece(item: DisplayItem): Piece {
  return isWorkCard(item)
    ? { item, work: true, steps: 1 }
    : { item, work: false, steps: 0 };
}

function groupOwners(members: readonly DisplayItem[]): ToolRunOwner[] {
  const owners: ToolRunOwner[] = [];
  for (const member of members) {
    if (member.type !== "assistant") continue;
    for (const call of member.view?.toolCalls ?? []) {
      owners.push({ call, owner: member });
    }
  }
  return owners;
}

function groupDiffs(
  owners: readonly ToolRunOwner[],
): Record<string, readonly DiffChunk[] | undefined> {
  const diffs: Record<string, readonly DiffChunk[] | undefined> = {};
  for (const { call, owner } of owners) {
    if (!call.id) continue;
    const chunks = owner.diffsByToolId[call.id] as DiffChunk[] | undefined;
    if (chunks) diffs[call.id] = chunks;
  }
  return diffs;
}

function groupCards(members: readonly DisplayItem[]): ToolRunCards {
  return {
    notices: members.filter(
      (member) => member.type !== "assistant" && member.type !== "diff_group",
    ).length,
    diffs: members.flatMap((member) =>
      member.type === "diff_group"
        ? member.diffs.flatMap((message) => message.content)
        : [],
    ),
  };
}

const memberCache = new WeakMap<DisplayItemAssistant, DisplayItemAssistant>();

function groupMember(item: DisplayItem): DisplayItem {
  if (item.type !== "assistant" || item.view) return item;
  const cached = memberCache.get(item);
  if (cached) return cached;
  const member: DisplayItemAssistant = {
    ...item,
    view: {
      ...EMPTY_VIEW,
      prose: Boolean(item.message.content?.trim()),
      reasoning: true,
      sources: true,
      footer: true,
      activeTools: true,
      toolCalls: [
        ...(item.message.server_executed_tools ?? []),
        ...(item.message.tool_calls ?? []),
      ],
    },
  };
  memberCache.set(item, member);
  return member;
}

const MEMBER_COMPARE_DEPTH = 3;

function isList(value: unknown): value is readonly unknown[] {
  return Array.isArray(value);
}

function sameContent(left: unknown, right: unknown, depth: number): boolean {
  if (Object.is(left, right)) return true;
  if (depth === 0) return false;
  if (isList(left) || isList(right)) {
    return (
      isList(left) &&
      isList(right) &&
      left.length === right.length &&
      left.every((value, index) => sameContent(value, right[index], depth - 1))
    );
  }
  if (!isRecord(left) || !isRecord(right)) return false;
  const keys = Object.keys(left);
  return (
    keys.length === Object.keys(right).length &&
    keys.every(
      (key) =>
        Object.prototype.hasOwnProperty.call(right, key) &&
        sameContent(left[key], right[key], depth - 1),
    )
  );
}

function sameMembers(
  previous: readonly DisplayItem[],
  members: readonly DisplayItem[],
): boolean {
  return sameContent(previous, members, MEMBER_COMPARE_DEPTH + 1);
}

function previousGroups(
  previous: readonly TranscriptDisplayItem[],
): ReadonlyMap<string, DisplayItemToolRun> {
  const groups = new Map<string, DisplayItemToolRun>();
  for (const item of previous) {
    if (item.type === "tool_run") groups.set(item.key, item);
  }
  return groups;
}

function toolRunItem(
  segmentItems: DisplayItem[],
  reusable: ReadonlyMap<string, DisplayItemToolRun>,
  merged: boolean,
): DisplayItemToolRun {
  const members = segmentItems.map(groupMember);
  const first = members[0];
  const key = `run:${first.key}`;
  const previous = reusable.get(key);
  if (previous?.merged === merged && sameMembers(previous.members, members))
    return previous;
  return assembleRun(key, members, merged);
}

function assembleRun(
  key: string,
  members: DisplayItem[],
  merged: boolean,
): DisplayItemToolRun {
  const owners = groupOwners(members);
  return {
    type: "tool_run",
    merged,
    key,
    messageIndex: members[0].messageIndex,
    members,
    owners,
    diffsByToolId: groupDiffs(owners),
    cards: groupCards(members),
  };
}

export function joinToolRuns(
  newest: DisplayItemToolRun,
  older: readonly {
    run: DisplayItemToolRun;
    offset: number;
    results: ResultIndex;
  }[],
): DisplayItemToolRun {
  if (!older.length) return newest;
  const members = older.flatMap(({ run, offset, results }) =>
    run.members.map(
      (item): DisplayItem => ({
        ...item,
        messageIndex: item.messageIndex + offset,
        ...(item.type === "assistant" ? { archivedResults: results } : {}),
      }),
    ),
  );
  return assembleRun(newest.key, members.concat(newest.members), true);
}

function isLongHistory(
  items: readonly DisplayItem[],
  historySize: number,
): boolean {
  if (historySize >= LONG_HISTORY_ROWS) return true;
  let calls = 0;
  for (const item of items) {
    if (item.type !== "assistant") continue;
    calls +=
      (item.message.tool_calls?.length ?? 0) +
      (item.message.server_executed_tools?.length ?? 0);
    if (calls >= LONG_HISTORY_CALLS) return true;
  }
  return false;
}

function isRequest(item: DisplayItem): boolean {
  if (item.type === "user") return isGenuineRequest(item.message);
  return item.type === "deferred" && item.message.role === "user";
}

function isChildResult(message: AssistantMessage): boolean {
  const receipt = agentToolExtra(message)?.delivery_receipt;
  return (
    isRecord(receipt) &&
    receipt.kind === "subagent_finished" &&
    receipt.outcome === "recorded"
  );
}

function hasAssistantIssue(message: AssistantMessage): boolean {
  return (
    isInterruptedAssistant(message) ||
    message.finish_reason === "abort" ||
    message.finish_reason === "error"
  );
}

// Look back through trailing notices, tool receipts and reports, not just the last row.
function replyBoundaries(
  items: readonly DisplayItem[],
  archived: boolean,
): Set<DisplayItem> {
  const boundaries = new Set<DisplayItem>();
  let needsReply = true;
  let tail = !archived;
  for (let i = items.length - 1; i >= 0; i--) {
    const item = items[i];
    if (isRequest(item)) {
      needsReply = true;
      tail = false;
    } else if (item.type === "assistant") {
      const result = isChildResult(item.message);
      if (result) continue;
      if (tail || item.isStreaming) boundaries.add(item);
      tail = false;
      if (
        needsReply &&
        !item.message.tool_calls?.length &&
        !hasAssistantIssue(item.message) &&
        item.message.content?.trim()
      ) {
        boundaries.add(item);
        needsReply = false;
      }
    }
  }
  return boundaries;
}

function isImportantEvent(
  item: Extract<DisplayItem, { type: "event" }>,
): boolean {
  const { event, dialog } = item;
  const tone = eventMessageTone(event);
  if (
    tone === "danger" ||
    tone === "warning" ||
    event.subkind === VERIFIER_REPORT_SUBKIND
  )
    return true;
  if (event.source === "agents.approval" && event.subkind !== "tool_decision")
    return true;
  if (
    event.source === "agents.notice" ||
    event.source === "chat.task_agent_monitor"
  )
    return true;
  if (
    event.source === "agents.spawn" &&
    isRecord(event.payload) &&
    event.payload.status
  )
    return true;
  if (
    dialog?.variant === "bubble" &&
    ["Question", "Approval", "Report", "Result", "Request"].includes(
      dialog.label,
    )
  )
    return true;
  const mail = peerMailOf(event);
  return mail?.kind === "request" || mail?.kind === "assignment";
}

function historyPiece(
  item: DisplayItem,
  boundaries: ReadonlySet<DisplayItem>,
): Piece {
  let work: boolean;
  let steps = 1;
  switch (item.type) {
    case "assistant": {
      const { message } = item;
      const calls = item.view?.toolCalls ?? [
        ...(message.server_executed_tools ?? []),
        ...(message.tool_calls ?? []),
      ];
      work =
        !boundaries.has(item) &&
        !hasAssistantIssue(message) &&
        !calls.some((call) =>
          FINAL_REPORT_TOOLS.has(normalizeToolName(call.function.name) ?? ""),
        );
      steps = Math.max(1, calls.length);
      break;
    }
    case "deferred":
      work =
        item.message.role === "compression_report" ||
        item.message.role === "summarization" ||
        item.message.role === "event";
      break;
    case "event":
    case "system":
    case "skill_report":
    case "skill_activated":
      work = true;
      break;
    case "plain_text":
      work = !item.goalCompletion && !item.voiceSpeaker;
      break;
    case "user":
      work =
        !isGenuineRequest(item.message) &&
        parseToolJobReceipt(item.message.extra?.tool_job)?.status ===
          "succeeded";
      break;
    case "tool_job_result":
      work = true;
      break;
    default:
      work = isWorkCard(item);
      break;
  }
  return { item, work, steps };
}

export function groupToolRuns(
  items: DisplayItem[],
  previous: readonly TranscriptDisplayItem[] = [],
  historySize = items.length,
  {
    held,
    archived = false,
    actionIndex,
  }: {
    held?: ReadonlySet<string>;
    archived?: boolean;
    actionIndex?: number;
  } = {},
): TranscriptDisplayItem[] {
  const merged = isLongHistory(items, historySize);
  const boundaries = merged ? replyBoundaries(items, archived) : null;
  let tail: DisplayItemAssistant | undefined;
  if (!merged && !archived) {
    for (let i = items.length - 1; i >= 0; i--) {
      const item = items[i];
      if (isRequest(item)) break;
      if (item.type === "assistant") {
        tail = item;
        break;
      }
    }
  }
  const output: TranscriptDisplayItem[] = [];
  const groups = previousGroups(previous);
  let segment: Piece[] = [];

  const close = (followed: boolean) => {
    const steps = segment.reduce((total, piece) => total + piece.steps, 0);
    if (
      (followed && steps >= (merged ? 1 : MIN_GROUP_STEPS)) ||
      segment.some(({ item }) => isWorkDetail(item))
    ) {
      output.push(
        toolRunItem(
          segment.map((piece) => piece.item),
          groups,
          merged,
        ),
      );
    } else {
      for (const piece of segment) output.push(piece.item);
    }
    segment = [];
  };

  for (const item of items) {
    if (item.messageIndex === actionIndex && item.type === "error") {
      close(true);
      output.push(item);
      continue;
    }
    const pieces = isWorkDetail(item)
      ? [{ item, work: true, steps: 1 }]
      : boundaries
        ? [historyPiece(item, boundaries)]
        : item.type === "assistant"
          ? assistantPieces(item)
          : [cardPiece(item)];
    if (!merged && item.type === "assistant") {
      if (item === tail && !item.message.content?.trim()) close(true);
      else if (
        item !== tail &&
        !held?.has(item.key) &&
        !hasAssistantIssue(item.message) &&
        item.message.content?.trim() &&
        !item.message.citations?.length &&
        item.message.tool_calls?.some(
          (call) => normalizeToolName(call.function.name) === "python",
        ) &&
        pieces.every(
          (piece) =>
            piece.work ||
            (piece.item.type === "assistant" && piece.item.view?.prose),
        )
      ) {
        segment.push({
          item,
          work: true,
          steps: item.message.tool_calls.length,
        });
        continue;
      }
    }
    for (const piece of pieces) {
      if (piece.work && !held?.has(piece.item.key)) {
        segment.push(piece);
      } else {
        close(true);
        output.push(piece.item);
      }
    }
  }
  close(archived || merged);
  return merged ? output : mergeUngroupedPieces(output);
}

function mergeUngroupedPieces(
  output: TranscriptDisplayItem[],
): TranscriptDisplayItem[] {
  const merged: TranscriptDisplayItem[] = [];
  for (let index = 0; index < output.length; index++) {
    const item = output[index];
    const source = item.type === "tool_run" ? undefined : pieceSource.get(item);
    const pieces = source ? piecesCache.get(source) : undefined;
    if (
      source &&
      pieces &&
      pieces.every((piece, offset) => output[index + offset] === piece.item)
    ) {
      merged.push(source);
      index += pieces.length - 1;
      continue;
    }
    merged.push(item);
  }
  return merged;
}
