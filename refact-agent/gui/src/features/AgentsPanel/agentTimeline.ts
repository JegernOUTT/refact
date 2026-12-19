import type { BackgroundAgentSummary } from "../../services/refact/types";
import {
  agentBlocker,
  agentEvidence,
  describeToolActivity,
  displayAgentTitle,
  firstLine,
  isTerminalAgent,
  parseRecordedTime,
  reportedProgress,
  type AgentTone,
  type EvidenceBasis,
} from "./agentActivity";

/**
 * Recorded milestones for the agents of one chat. Every entry carries an
 * engine-recorded time; agents without recorded times contribute nothing.
 */
export type AgentMilestoneKind =
  | "started"
  | "question_asked"
  | "question_answered"
  | "handoff"
  | "completed"
  | "failed"
  | "cancelled"
  | "interrupted"
  | "run_ended"
  | "last_active";

export type TimelineFilter = "all" | "needs_you" | "results" | "problems";

export const TIMELINE_FILTERS: readonly TimelineFilter[] = [
  "all",
  "needs_you",
  "results",
  "problems",
];

export type AgentMilestone = {
  id: string;
  agentId: string;
  agentTitle: string;
  childChatId: string | null;
  kind: AgentMilestoneKind;
  label: string;
  /** Observed detail (engine-recorded). */
  detail: string | null;
  /** The agent's own claim attached to this milestone, if any. */
  claim: string | null;
  basis: EvidenceBasis;
  at: number;
  tone: AgentTone;
  filters: readonly TimelineFilter[];
  /** Counts toward the since-you-left digest. Live activity does not. */
  digest: boolean;
};

const KIND_ORDER: Record<AgentMilestoneKind, number> = {
  last_active: 0,
  completed: 1,
  failed: 1,
  cancelled: 1,
  interrupted: 1,
  run_ended: 2,
  handoff: 3,
  question_answered: 4,
  question_asked: 5,
  started: 6,
};

function outcomeDetail(agent: BackgroundAgentSummary): string | null {
  const parts = agentEvidence(agent)
    .filter(
      (fact) =>
        fact.basis === "observed" &&
        (fact.key === "files" ||
          fact.key === "merge" ||
          fact.key === "report-check"),
    )
    .map((fact) => fact.value);
  return parts.length > 0 ? parts.join(" · ") : null;
}

function agentMilestones(agent: BackgroundAgentSummary): AgentMilestone[] {
  const agentTitle = displayAgentTitle(agent);
  const base = {
    agentId: agent.agent_id,
    agentTitle,
    childChatId: agent.child_chat_id,
  };
  const milestones: AgentMilestone[] = [];
  const push = (
    milestone: Omit<AgentMilestone, keyof typeof base | "id"> & {
      suffix?: string;
    },
  ) => {
    const { suffix, ...rest } = milestone;
    milestones.push({
      ...base,
      ...rest,
      id: [agent.agent_id, rest.kind, suffix ?? ""].join("\u0000"),
    });
  };

  const started = parseRecordedTime(agent.started_at);
  if (started !== null)
    push({
      kind: "started",
      label: "Started",
      detail: null,
      claim: null,
      basis: "observed",
      at: started,
      tone: "accent",
      filters: ["all"],
      digest: true,
    });

  for (const question of agent.questions ?? []) {
    const asked = parseRecordedTime(question.asked_at);
    const text = question.text.trim() || null;
    if (asked !== null) {
      const open = question.answer == null && !isTerminalAgent(agent);
      push({
        kind: "question_asked",
        suffix: question.id,
        label: "Asked a question",
        detail: text,
        claim: null,
        basis: "observed",
        at: asked,
        tone: open ? "warning" : "muted",
        filters: open ? ["all", "needs_you"] : ["all"],
        digest: true,
      });
    }
    const answered = parseRecordedTime(question.answered_at);
    if (answered !== null && question.answer != null)
      push({
        kind: "question_answered",
        suffix: question.id,
        label: "Question answered",
        detail: text,
        claim: null,
        basis: "observed",
        at: answered,
        tone: "muted",
        filters: ["all"],
        digest: true,
      });
  }

  const handoff = agent.handoff;
  if (
    handoff &&
    typeof handoff.claimed_at_ms === "number" &&
    Number.isFinite(handoff.claimed_at_ms) &&
    handoff.claimed_at_ms > 0
  ) {
    const gaps = handoff.gaps.length;
    push({
      kind: "handoff",
      label: "Reported handoff",
      detail: null,
      claim:
        handoff.sufficiency === "gaps_reported"
          ? `${gaps} brief ${gaps === 1 ? "gap" : "gaps"} reported`
          : handoff.sufficiency === "sufficient"
            ? "Brief was sufficient"
            : "Brief sufficiency unknown",
      basis: "reported",
      at: handoff.claimed_at_ms,
      tone: handoff.sufficiency === "gaps_reported" ? "warning" : "muted",
      filters: ["all", "results"],
      digest: true,
    });
  }

  const finished = parseRecordedTime(agent.finished_at);
  if (finished !== null) {
    const blocker = agentBlocker(agent);
    const problem =
      blocker !== null &&
      (blocker.kind === "conflict" ||
        blocker.kind === "merge_failed" ||
        blocker.kind === "report_unmet");
    if (agent.status === "completed")
      push({
        kind: "completed",
        label: "Completed",
        detail: outcomeDetail(agent) ?? (problem ? blocker.label : null),
        claim: firstLine(agent.result_summary),
        basis: "observed",
        at: finished,
        tone: problem ? "warning" : "success",
        filters: problem ? ["all", "results", "problems"] : ["all", "results"],
        digest: true,
      });
    else if (agent.status === "failed")
      push({
        kind: "failed",
        label: "Failed",
        detail: firstLine(agent.error),
        claim: null,
        basis: "observed",
        at: finished,
        tone: "danger",
        filters: ["all", "problems"],
        digest: true,
      });
    else if (agent.status === "cancelled")
      push({
        kind: "cancelled",
        label: "Cancelled",
        detail: firstLine(agent.error),
        claim: null,
        basis: "observed",
        at: finished,
        tone: "muted",
        filters: ["all", "problems"],
        digest: true,
      });
    else if (agent.status === "interrupted")
      push({
        kind: "interrupted",
        label: "Interrupted",
        detail: firstLine(agent.error),
        claim: null,
        basis: "observed",
        at: finished,
        tone: "warning",
        filters: ["all", "problems"],
        digest: true,
      });
    else
      push({
        kind: "run_ended",
        label: "Previous run ended",
        detail: null,
        claim: null,
        basis: "observed",
        at: finished,
        tone: "muted",
        filters: ["all"],
        digest: true,
      });
  }

  const active = parseRecordedTime(agent.last_activity);
  if (active !== null && !isTerminalAgent(agent)) {
    const activity = describeToolActivity(agent.current_tool);
    push({
      kind: "last_active",
      label: "Last active",
      detail: activity
        ? [activity.label, activity.detail].filter(Boolean).join(" · ")
        : null,
      claim: reportedProgress(agent),
      basis: "observed",
      at: active,
      tone: "accent",
      filters: ["all"],
      digest: false,
    });
  }
  return milestones;
}

export function buildAgentTimeline(
  agents: readonly BackgroundAgentSummary[],
): AgentMilestone[] {
  return agents
    .flatMap(agentMilestones)
    .sort(
      (left, right) =>
        right.at - left.at ||
        KIND_ORDER[left.kind] - KIND_ORDER[right.kind] ||
        left.agentId.localeCompare(right.agentId) ||
        left.id.localeCompare(right.id),
    );
}

export function filterTimeline(
  milestones: readonly AgentMilestone[],
  filter: TimelineFilter,
): AgentMilestone[] {
  return milestones.filter((milestone) => milestone.filters.includes(filter));
}

export function countTimelineFilters(
  milestones: readonly AgentMilestone[],
): Record<TimelineFilter, number> {
  const counts: Record<TimelineFilter, number> = {
    all: 0,
    needs_you: 0,
    results: 0,
    problems: 0,
  };
  for (const milestone of milestones)
    for (const filter of milestone.filters) counts[filter] += 1;
  return counts;
}

/**
 * The newest engine-recorded time in the roster: the value an explicit
 * "mark read" stores, so read state never depends on the local clock.
 */
export function timelineWatermark(
  milestones: readonly AgentMilestone[],
): number | null {
  let watermark: number | null = null;
  for (const milestone of milestones)
    if (watermark === null || milestone.at > watermark)
      watermark = milestone.at;
  return watermark;
}

export function isUnseenMilestone(
  milestone: AgentMilestone,
  cursor: number | null,
): boolean {
  return cursor === null || milestone.at > cursor;
}

export type AgentWaiting = {
  agentId: string;
  title: string;
  reason: string;
};

export type AgentDigestCounts = {
  finished: number;
  failed: number;
  cancelled: number;
  questions: number;
  handoffs: number;
  started: number;
};

export type AgentDigest = {
  /** A last-seen cursor exists for this chat. */
  reviewed: boolean;
  /** Digest milestones newer than the cursor, newest first. */
  unseen: AgentMilestone[];
  unseenAgentIds: ReadonlySet<string>;
  counts: AgentDigestCounts;
  /** Current blockers that need the user, independent of read state. */
  waiting: AgentWaiting[];
  /** What an explicit mark-read would store. */
  watermark: number | null;
};

export function buildAgentDigest(
  agents: readonly BackgroundAgentSummary[],
  milestones: readonly AgentMilestone[],
  cursor: number | null,
): AgentDigest {
  const unseen = milestones.filter(
    (milestone) => milestone.digest && isUnseenMilestone(milestone, cursor),
  );
  const counts: AgentDigestCounts = {
    finished: 0,
    failed: 0,
    cancelled: 0,
    questions: 0,
    handoffs: 0,
    started: 0,
  };
  for (const milestone of unseen) {
    if (milestone.kind === "completed") counts.finished += 1;
    if (milestone.kind === "failed" || milestone.kind === "interrupted")
      counts.failed += 1;
    if (milestone.kind === "cancelled") counts.cancelled += 1;
    if (milestone.kind === "question_asked") counts.questions += 1;
    if (milestone.kind === "handoff") counts.handoffs += 1;
    if (milestone.kind === "started") counts.started += 1;
  }
  const waiting: AgentWaiting[] = [];
  for (const agent of agents) {
    const blocker = agentBlocker(agent);
    if (
      blocker &&
      !isTerminalAgent(agent) &&
      (blocker.kind === "question" || blocker.kind === "approval")
    )
      waiting.push({
        agentId: agent.agent_id,
        title: displayAgentTitle(agent),
        reason: blocker.label,
      });
  }
  return {
    reviewed: cursor !== null,
    unseen,
    unseenAgentIds: new Set(unseen.map((milestone) => milestone.agentId)),
    counts,
    waiting,
    watermark: timelineWatermark(milestones),
  };
}

export function digestCountsText(counts: AgentDigestCounts): string[] {
  const parts: string[] = [];
  const add = (value: number, one: string, many: string) => {
    if (value > 0) parts.push(`${value} ${value === 1 ? one : many}`);
  };
  add(counts.finished, "finished", "finished");
  add(counts.failed, "failed", "failed");
  add(counts.cancelled, "cancelled", "cancelled");
  add(counts.questions, "question", "questions");
  add(counts.handoffs, "handoff", "handoffs");
  add(counts.started, "started", "started");
  return parts;
}
