import type {
  BackgroundAgentMergeStatus,
  BackgroundAgentStatus,
  BackgroundAgentSummary,
} from "../../services/refact/types";
import { stripAgentKindPrefix } from "../../utils/displayNames";
import {
  formatToolDisplayName,
  normalizeToolName,
} from "../../utils/toolNameAliases";

/**
 * Pure presentation helpers that turn a background-agent roster record into
 * supervision-first language: what the agent is doing, what blocks it, what it
 * produced, and which facts the engine observed versus what the agent
 * reported about itself. Nothing here invents times, counts or outcomes; every
 * value is derived from fields recorded on the summary.
 */

export type AgentTone = "accent" | "success" | "warning" | "danger" | "muted";

/** `observed` facts are recorded by the engine; `reported` facts are the agent's own claims. */
export type EvidenceBasis = "observed" | "reported";

export type AgentActivityCategory =
  | "read"
  | "explore"
  | "search"
  | "recall"
  | "analyze"
  | "review"
  | "edit"
  | "run"
  | "test"
  | "check"
  | "build"
  | "git"
  | "python"
  | "web"
  | "browser"
  | "delegate"
  | "coordinate"
  | "wait"
  | "ask"
  | "plan"
  | "report"
  | "merge"
  | "remember"
  | "skill"
  | "tool";

export type SemanticActivity = {
  category: AgentActivityCategory;
  /** Present-participle phrase, e.g. "Editing" or "Running tests". */
  label: string;
  /** Compact detail such as a file basename or command preview. */
  detail: string | null;
  /** Untrimmed engine preview for tooltips. */
  fullDetail: string | null;
  /** Normalized tool name. */
  tool: string;
  /** The raw `current_tool` value recorded by the engine. */
  raw: string;
};

const TERMINAL_STATUSES: ReadonlySet<BackgroundAgentStatus> = new Set([
  "completed",
  "failed",
  "cancelled",
  "interrupted",
]);

export function isTerminalAgent(agent: BackgroundAgentSummary): boolean {
  return TERMINAL_STATUSES.has(agent.status);
}

export function displayAgentTitle(agent: BackgroundAgentSummary): string {
  const raw = agent.title || agent.agent_id;
  return stripAgentKindPrefix(raw) || raw;
}

export function pendingQuestionCount(agent: BackgroundAgentSummary): number {
  if (
    typeof agent.pending_questions === "number" &&
    Number.isFinite(agent.pending_questions) &&
    agent.pending_questions >= 0
  )
    return agent.pending_questions;
  return (agent.questions ?? []).filter((question) => question.answer == null)
    .length;
}

type CategoryRule = {
  category: AgentActivityCategory;
  label: string;
  /** The preview is a path; show its basename. */
  path?: boolean;
};

const TOOL_CATEGORIES: Partial<Record<string, CategoryRule>> = {
  cat: { category: "read", label: "Reading", path: true },
  tree: { category: "explore", label: "Exploring files", path: true },
  glob: { category: "explore", label: "Exploring files" },
  roots: { category: "explore", label: "Exploring files" },
  search_pattern: { category: "search", label: "Searching code" },
  search_symbol_definition: { category: "search", label: "Searching code" },
  search_trajectories: { category: "recall", label: "Recalling context" },
  get_trajectory_context: { category: "recall", label: "Recalling context" },
  knowledge: { category: "recall", label: "Recalling context" },
  task_mem_search: { category: "recall", label: "Recalling context" },
  task_mem_get: { category: "recall", label: "Recalling context" },
  task_mem_inbox: { category: "recall", label: "Recalling context" },
  doc_get: { category: "recall", label: "Recalling context" },
  doc_list: { category: "recall", label: "Recalling context" },
  doc_history: { category: "recall", label: "Recalling context" },
  codegraph_overview: { category: "analyze", label: "Analyzing code" },
  code_health: { category: "analyze", label: "Analyzing code" },
  code_map: { category: "analyze", label: "Analyzing code" },
  code_why: { category: "analyze", label: "Analyzing code" },
  code_duplication: { category: "analyze", label: "Analyzing code" },
  dead_code: { category: "analyze", label: "Analyzing code" },
  git_risk: { category: "analyze", label: "Analyzing code" },
  pr_blast: { category: "analyze", label: "Analyzing code" },
  security_scan: { category: "analyze", label: "Analyzing code" },
  agent_diff: { category: "review", label: "Reviewing changes" },
  create_textdoc: { category: "edit", label: "Editing", path: true },
  update_textdoc: { category: "edit", label: "Editing", path: true },
  update_textdoc_anchored: { category: "edit", label: "Editing", path: true },
  update_textdoc_by_lines: { category: "edit", label: "Editing", path: true },
  update_textdoc_regex: { category: "edit", label: "Editing", path: true },
  apply_patch: { category: "edit", label: "Editing files" },
  undo_textdoc: { category: "edit", label: "Reverting", path: true },
  mv: { category: "edit", label: "Moving", path: true },
  rm: { category: "edit", label: "Removing", path: true },
  shell: { category: "run", label: "Running command" },
  shell_service: { category: "run", label: "Running service" },
  process_start: { category: "run", label: "Running command" },
  process_write_stdin: { category: "run", label: "Driving terminal" },
  python: { category: "python", label: "Running Python" },
  web: { category: "web", label: "Reading the web" },
  web_search: { category: "web", label: "Searching the web" },
  chrome: { category: "browser", label: "Using the browser" },
  subagent: { category: "delegate", label: "Delegating work" },
  spawn_agent: { category: "delegate", label: "Delegating work" },
  spawn_agents_batch: { category: "delegate", label: "Delegating work" },
  assign_agent: { category: "delegate", label: "Delegating work" },
  task_start: { category: "delegate", label: "Delegating work" },
  agent_steer: { category: "coordinate", label: "Coordinating agents" },
  agent_message: { category: "coordinate", label: "Coordinating agents" },
  agents_overview: { category: "coordinate", label: "Checking on agents" },
  check_agents: { category: "coordinate", label: "Checking on agents" },
  cancel_agent: { category: "coordinate", label: "Coordinating agents" },
  planner_reply: { category: "coordinate", label: "Coordinating agents" },
  task_broadcast: { category: "coordinate", label: "Coordinating agents" },
  wait: { category: "wait", label: "Waiting" },
  process_read: { category: "wait", label: "Watching output" },
  process_subscribe: { category: "wait", label: "Watching output" },
  ask_questions: { category: "ask", label: "Asking a question" },
  agent_ask_planner: { category: "ask", label: "Asking the planner" },
  set_goal: { category: "plan", label: "Planning" },
  update_goal: { category: "plan", label: "Planning" },
  get_goal: { category: "plan", label: "Planning" },
  tasks_set: { category: "plan", label: "Planning" },
  set_trajectory_label: { category: "plan", label: "Planning" },
  validate_goal: { category: "check", label: "Checking the goal" },
  task_verify_card: { category: "check", label: "Verifying work" },
  progress_report: { category: "report", label: "Reporting progress" },
  agent_update: { category: "report", label: "Reporting progress" },
  agent_pulse: { category: "report", label: "Reporting progress" },
  agent_complete: { category: "report", label: "Finishing" },
  agent_finish: { category: "report", label: "Finishing" },
  agent_fail: { category: "report", label: "Reporting failure" },
  task_done: { category: "report", label: "Finishing" },
  finalize_card: { category: "report", label: "Finishing" },
  worktree_merge: { category: "merge", label: "Merging changes" },
  merge_ready_in_order: { category: "merge", label: "Merging changes" },
  create_knowledge: { category: "remember", label: "Saving notes" },
  task_mem_save: { category: "remember", label: "Saving notes" },
  doc_create: { category: "remember", label: "Writing notes" },
  doc_update: { category: "remember", label: "Writing notes" },
  doc_append: { category: "remember", label: "Writing notes" },
  activate_skill: { category: "skill", label: "Loading a skill" },
};

const COMMAND_RULES: {
  pattern: RegExp;
  category: AgentActivityCategory;
  label: string;
}[] = [
  {
    pattern:
      /\b(?:vitest|jest|pytest|nextest|mocha)\b|\bplaywright\s+test\b|\b(?:cargo|go|npm|pnpm|yarn|bun|deno|make|dotnet|mvn|gradle)\s+(?:run\s+)?test\b/u,
    category: "test",
    label: "Running tests",
  },
  {
    pattern:
      /\b(?:eslint|clippy|tsc|mypy|ruff|prettier)\b|\b(?:cargo|npm|pnpm|yarn|bun)\s+(?:run\s+)?(?:lint|check|fmt|typecheck|types)\b/u,
    category: "check",
    label: "Checking code",
  },
  {
    pattern:
      /\b(?:cargo|npm|pnpm|yarn|bun|go|make|vite|webpack)\s+(?:run\s+)?build\b/u,
    category: "build",
    label: "Building",
  },
  { pattern: /^git\s/u, category: "git", label: "Using git" },
];

const RAW_TOOL = /^([A-Za-z][A-Za-z0-9_.-]*)(?::\s*([\s\S]*))?$/u;
const TOOL_PREFIX = /^(?:functions\.|mcp__refact__|mcp_refact_)/u;

function basename(value: string): string {
  const trimmed = value.trim().replace(/[\\/]+$/u, "");
  const parts = trimmed.split(/[\\/]/u);
  return parts[parts.length - 1] || trimmed;
}

function looksLikePath(value: string): boolean {
  return !/\s/u.test(value.trim()) && /[\\/]/u.test(value);
}

/**
 * Maps an engine `current_tool` value (`"<tool>"` or `"<tool>: <preview>"`)
 * to a semantic activity. Returns `null` for empty values.
 */
export function describeToolActivity(
  raw: string | null | undefined,
): SemanticActivity | null {
  const value = raw?.trim();
  if (!value) return null;
  const match = RAW_TOOL.exec(value);
  if (!match) {
    return {
      category: "tool",
      label: "Working",
      detail: value,
      fullDetail: value,
      tool: value,
      raw: value,
    };
  }
  const tool = normalizeToolName(match[1].replace(TOOL_PREFIX, "")) ?? match[1];
  const preview = nonEmpty(match.at(2));
  let rule: CategoryRule = TOOL_CATEGORIES[tool] ?? {
    category: tool.startsWith("cmdline_") ? "run" : "tool",
    label: tool.startsWith("cmdline_")
      ? "Running command"
      : `Using ${formatToolDisplayName(tool)}`,
  };
  if (rule.category === "run" && preview) {
    const command = COMMAND_RULES.find((candidate) =>
      candidate.pattern.test(preview.toLowerCase()),
    );
    if (command) rule = { category: command.category, label: command.label };
  }
  const detail =
    preview === null
      ? null
      : rule.path === true ||
          (rule.category === "edit" && looksLikePath(preview))
        ? basename(preview)
        : preview;
  return {
    category: rule.category,
    label:
      rule.label === "Editing" && detail === null
        ? "Editing files"
        : rule.label,
    detail,
    fullDetail: preview,
    tool,
    raw: value,
  };
}

/** Trimmed text, or `null` when absent or blank. */
export function nonEmpty(value: string | null | undefined): string | null {
  const trimmed = value?.trim();
  return trimmed ? trimmed : null;
}

const STEP_PROGRESS = /^step \d+$/iu;

/**
 * Progress text written by the agent itself through `progress_report`.
 * Engine-generated `step N` markers are not claims and are excluded.
 */
export function reportedProgress(agent: BackgroundAgentSummary): string | null {
  const progress = agent.progress?.trim();
  if (!progress || STEP_PROGRESS.test(progress)) return null;
  return progress;
}

export function firstLine(text: string | null | undefined): string | null {
  if (!text) return null;
  for (const line of text.split(/\r?\n/u)) {
    const cleaned = line
      .replace(/^\s{0,3}(?:#{1,6}\s+|[-*+]\s+|>\s*)/u, "")
      .replace(/\*\*|__/gu, "")
      .trim();
    if (cleaned) return cleaned;
  }
  return null;
}

export type AgentBlockerKind =
  | "question"
  | "approval"
  | "failed"
  | "interrupted"
  | "conflict"
  | "merge_failed"
  | "report_unmet"
  | "error";

export type AgentBlocker = {
  kind: AgentBlockerKind;
  label: string;
  detail: string | null;
  tone: AgentTone;
};

export function agentBlocker(
  agent: BackgroundAgentSummary,
): AgentBlocker | null {
  const terminal = isTerminalAgent(agent);
  const questions = pendingQuestionCount(agent);
  if (!terminal && questions > 0) {
    const first = (agent.questions ?? []).find(
      (question) => question.answer == null,
    );
    return {
      kind: "question",
      label:
        questions === 1
          ? "Waiting for your answer"
          : `Waiting for ${questions} answers`,
      detail: nonEmpty(first?.text),
      tone: "warning",
    };
  }
  if (agent.status === "waiting_for_approval")
    return {
      kind: "approval",
      label: "Waiting for approval",
      detail: null,
      tone: "warning",
    };
  if (agent.status === "failed")
    return {
      kind: "failed",
      label: "Failed",
      detail: nonEmpty(agent.error),
      tone: "danger",
    };
  if (agent.status === "interrupted")
    return {
      kind: "interrupted",
      label: "Interrupted",
      detail: nonEmpty(agent.error),
      tone: "warning",
    };
  if (
    agent.merge_status === "conflict" ||
    (!agent.merge_status && agent.conflict_summary?.trim())
  )
    return {
      kind: "conflict",
      label:
        agent.merge_status === "conflict"
          ? "Merge conflict"
          : "Conflicts detected",
      detail: nonEmpty(agent.conflict_summary),
      tone: "danger",
    };
  if (agent.merge_status === "failed")
    return {
      kind: "merge_failed",
      label: "Merge failed",
      detail: nonEmpty(agent.conflict_summary) ?? nonEmpty(agent.error),
      tone: "danger",
    };
  if (agent.deliverable_status && !agent.deliverable_status.met)
    return {
      kind: "report_unmet",
      label: "Report check failed",
      detail: reportCheckDetail(agent) || null,
      tone: "warning",
    };
  if (!terminal && agent.error?.trim())
    return {
      kind: "error",
      label: "Error",
      detail: agent.error.trim(),
      tone: "danger",
    };
  return null;
}

function reportCheckDetail(agent: BackgroundAgentSummary): string {
  const status = agent.deliverable_status;
  if (!status) return "";
  return [
    status.missing_sections.length > 0
      ? `Missing ${status.missing_sections.join(", ")}`
      : null,
    status.schema_error ? `Output schema: ${status.schema_error}` : null,
    status.evidence_missing ? "Evidence section missing" : null,
  ]
    .filter((part): part is string => part !== null)
    .join(" · ");
}

export type AgentState = {
  label: string;
  tone: AgentTone;
};

// Partial: the wire only guarantees that `status` is a string.
const STATUS_STATE: Partial<Record<string, AgentState>> = {
  queued: { label: "Queued", tone: "muted" },
  running: { label: "Working", tone: "accent" },
  waiting_for_approval: { label: "Waiting for approval", tone: "warning" },
  completed: { label: "Completed", tone: "success" },
  failed: { label: "Failed", tone: "danger" },
  cancelled: { label: "Cancelled", tone: "muted" },
  interrupted: { label: "Interrupted", tone: "warning" },
};

export function agentState(agent: BackgroundAgentSummary): AgentState {
  return STATUS_STATE[agent.status] ?? { label: "Unknown", tone: "muted" };
}

export type DiffStat = {
  files: number | null;
  insertions: number | null;
  deletions: number | null;
};

/** Parses the summary line of `git diff --stat` recorded by the engine. */
export function parseDiffStat(
  summary: string | null | undefined,
): DiffStat | null {
  if (!summary) return null;
  const lines = summary.trim().split(/\r?\n/u);
  const last = lines[lines.length - 1] ?? "";
  const files = /(\d+) files? changed/u.exec(last);
  const insertions = /(\d+) insertions?\(\+\)/u.exec(last);
  const deletions = /(\d+) deletions?\(-\)/u.exec(last);
  if (!files && !insertions && !deletions) return null;
  return {
    files: files ? Number(files[1]) : null,
    insertions: insertions ? Number(insertions[1]) : null,
    deletions: deletions ? Number(deletions[1]) : null,
  };
}

export type AgentEvidence = {
  key: string;
  label: string;
  value: string;
  basis: EvidenceBasis;
  tone: AgentTone;
  title?: string;
};

const MERGE_EVIDENCE: Record<
  BackgroundAgentMergeStatus,
  { value: string; tone: AgentTone }
> = {
  pending: { value: "Merge pending", tone: "muted" },
  merged: { value: "Merged", tone: "success" },
  conflict: { value: "Merge conflict", tone: "danger" },
  skipped: { value: "Not merged", tone: "muted" },
  failed: { value: "Merge failed", tone: "danger" },
};

const REPORT_CHECK_TITLE =
  "The engine checked the report's required structure, not whether the work is correct.";

/**
 * High-value facts in priority order: observed engine evidence first, then the
 * agent's own claims. Raw model, token and cost data are intentionally absent.
 */
export function agentEvidence(agent: BackgroundAgentSummary): AgentEvidence[] {
  const evidence: AgentEvidence[] = [];
  const files = agent.edited_files.length;
  const diff = parseDiffStat(agent.diff_summary);
  if (files > 0) {
    const churn =
      diff && (diff.insertions !== null || diff.deletions !== null)
        ? ` · +${diff.insertions ?? 0} −${diff.deletions ?? 0}`
        : "";
    evidence.push({
      key: "files",
      label: "Changed files",
      value: `${files} ${files === 1 ? "file" : "files"}${churn}`,
      basis: "observed",
      tone: "muted",
      title: agent.edited_files.join("\n"),
    });
  }
  if (agent.merge_status) {
    const merge = MERGE_EVIDENCE[agent.merge_status];
    evidence.push({
      key: "merge",
      label: "Merge",
      value: merge.value,
      basis: "observed",
      tone: merge.tone,
      title: agent.conflict_summary ?? undefined,
    });
  }
  if (agent.deliverable_status) {
    evidence.push({
      key: "report-check",
      label: "Report check",
      value: agent.deliverable_status.met
        ? "Report check passed"
        : "Report check failed",
      basis: "observed",
      tone: agent.deliverable_status.met ? "success" : "warning",
      title: [REPORT_CHECK_TITLE, reportCheckDetail(agent)]
        .filter(Boolean)
        .join(" "),
    });
  } else if (agent.deliverable && isTerminalAgent(agent)) {
    evidence.push({
      key: "report-check",
      label: "Report check",
      value: "Report not checked",
      basis: "observed",
      tone: "muted",
      title: REPORT_CHECK_TITLE,
    });
  }
  const questions = pendingQuestionCount(agent);
  if (questions > 0 && !isTerminalAgent(agent)) {
    evidence.push({
      key: "questions",
      label: "Open questions",
      value: `${questions} open ${questions === 1 ? "question" : "questions"}`,
      basis: "observed",
      tone: "warning",
    });
  }
  if (agent.step_count > 0) {
    evidence.push({
      key: "steps",
      label: "Steps",
      value: `${agent.step_count} ${agent.step_count === 1 ? "step" : "steps"}`,
      basis: "observed",
      tone: "muted",
    });
  }
  const handoff = agent.handoff;
  if (handoff && handoff.sufficiency === "gaps_reported") {
    const gaps = handoff.gaps.length;
    evidence.push({
      key: "handoff",
      label: "Handoff",
      value: `${gaps} brief ${gaps === 1 ? "gap" : "gaps"}`,
      basis: "reported",
      tone: "warning",
      title: handoff.gaps.map((gap) => gap.detail).join("\n"),
    });
  }
  return evidence;
}

export type AgentUsage = {
  model: string | null;
  tokens: number | null;
  costUsd: number | null;
};

export function agentUsage(agent: BackgroundAgentSummary): AgentUsage {
  const tokens =
    typeof agent.tokens_used === "number" &&
    Number.isFinite(agent.tokens_used) &&
    agent.tokens_used > 0
      ? agent.tokens_used
      : null;
  const costUsd =
    typeof agent.cost_usd === "number" &&
    Number.isFinite(agent.cost_usd) &&
    agent.cost_usd > 0
      ? agent.cost_usd
      : null;
  return {
    model: agent.model ?? agent.model_type ?? null,
    tokens,
    costUsd,
  };
}

export type AgentHeadline = {
  /** Primary state phrase for the collapsed row. */
  label: string;
  tone: AgentTone;
  /** Supporting detail (file, command, question, error…); may be null. */
  detail: string | null;
  /** Full detail for tooltips. */
  title: string | null;
};

export type AgentSupervisionSummary = {
  title: string;
  state: AgentState;
  headline: AgentHeadline;
  activity: SemanticActivity | null;
  blocker: AgentBlocker | null;
  /** The agent's own latest progress line. */
  reportedProgress: string | null;
  /** The agent's own final report. */
  reportedResult: string | null;
  evidence: AgentEvidence[];
  usage: AgentUsage;
};

export function summarizeAgent(
  agent: BackgroundAgentSummary,
): AgentSupervisionSummary {
  const terminal = isTerminalAgent(agent);
  const state = agentState(agent);
  const activity = terminal ? null : describeToolActivity(agent.current_tool);
  const blocker = agentBlocker(agent);
  const progress = reportedProgress(agent);
  const result = nonEmpty(agent.result_summary);
  let headline: AgentHeadline;
  if (blocker) {
    headline = {
      label: blocker.label,
      tone: blocker.tone,
      detail: blocker.detail ? firstLine(blocker.detail) : null,
      title: blocker.detail,
    };
  } else if (activity) {
    headline = {
      label: activity.label,
      tone: "accent",
      detail: activity.detail,
      title: activity.fullDetail,
    };
  } else if (agent.status === "running" && agent.step_count > 0) {
    headline = {
      label: state.label,
      tone: state.tone,
      detail: `step ${agent.step_count}`,
      title: null,
    };
  } else {
    headline = {
      label: state.label,
      tone: state.tone,
      detail: null,
      title: null,
    };
  }
  return {
    title: displayAgentTitle(agent),
    state,
    headline,
    activity,
    blocker,
    reportedProgress: terminal ? null : progress,
    reportedResult: result,
    evidence: agentEvidence(agent),
    usage: agentUsage(agent),
  };
}

export function parseRecordedTime(
  value: string | null | undefined,
): number | null {
  if (!value) return null;
  const parsed = Date.parse(value);
  return Number.isFinite(parsed) ? parsed : null;
}

/** Relative wording for an engine-recorded time; future skew reads as "just now". */
export function formatRelativeTime(at: number, now: number): string {
  const elapsed = Math.max(0, now - at);
  const minute = 60_000;
  if (elapsed < 45_000) return "just now";
  if (elapsed < 60 * minute)
    return `${Math.max(1, Math.round(elapsed / minute))}m ago`;
  const hours = Math.floor(elapsed / (60 * minute));
  if (hours < 24) return `${hours}h ago`;
  const days = Math.floor(hours / 24);
  if (days < 7) return `${days}d ago`;
  return new Date(at).toLocaleDateString();
}

export function formatTokenCount(tokens: number): string {
  if (tokens < 1000) return `${tokens}`;
  if (tokens < 1_000_000)
    return `${(tokens / 1000).toFixed(tokens >= 10_000 ? 0 : 1)}k`;
  return `${(tokens / 1_000_000).toFixed(1)}M`;
}

export function formatCostUsd(cost: number | null | undefined): string | null {
  if (
    cost === null ||
    cost === undefined ||
    !Number.isFinite(cost) ||
    cost <= 0
  )
    return null;
  return `$${cost.toFixed(cost < 0.01 ? 4 : 2)}`;
}
