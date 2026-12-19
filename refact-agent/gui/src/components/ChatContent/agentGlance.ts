import type { BackgroundAgentSummary } from "../../services/refact/types";
import {
  silentDefaults,
  type AttentionQueue,
} from "../../services/refact/attentionTypes";
import { activeBackgroundAgents } from "../../features/Chat/Thread/selectors";
import { pendingQuestions } from "../BackgroundAgentCard/backgroundAgentPresentation";

/** Aggregate state of every agent this chat started, its descendants included. */
export type AgentGlance = {
  total: number;
  /** Live agents blocked on the reader: an approval or unanswered questions. */
  needsYou: number;
  approvals: number;
  questions: number;
  /** Live agents running or queued and not blocked on the reader. */
  working: number;
  queued: number;
  done: number;
  failed: number;
  /** Cancelled or interrupted before finishing. */
  stopped: number;
  /** Finished agents whose merge failed or whose deliverable is not met. */
  review: number;
  latest: AgentActivity | null;
};

export type AgentActivity = {
  agentId: string;
  title: string;
  detail: string | null;
};

export type AttentionGlance = {
  waiting: number;
  blocking: number;
  /** Settled questions where a default was applied instead of an answer. */
  defaulted: number;
};

export type GlancePartKind =
  | "needs_you"
  | "working"
  | "failed"
  | "review"
  | "done"
  | "stopped";

export type GlancePart = {
  kind: GlancePartKind;
  count: number;
  label: string;
};

function nonEmpty(value: string | null | undefined): string | null {
  const trimmed = value?.trim();
  return trimmed ? trimmed : null;
}

function needsReview(agent: BackgroundAgentSummary): boolean {
  return (
    agent.merge_status === "conflict" ||
    agent.merge_status === "failed" ||
    agent.deliverable_status?.met === false
  );
}

export function summarizeAgents(
  agents: readonly BackgroundAgentSummary[],
): AgentGlance {
  const glance: AgentGlance = {
    total: agents.length,
    needsYou: 0,
    approvals: 0,
    questions: 0,
    working: 0,
    queued: 0,
    done: 0,
    failed: 0,
    stopped: 0,
    review: 0,
    latest: null,
  };
  for (const agent of agents) {
    switch (agent.status) {
      case "completed":
        glance.done += 1;
        if (needsReview(agent)) glance.review += 1;
        break;
      case "failed":
        glance.failed += 1;
        break;
      case "cancelled":
      case "interrupted":
        glance.stopped += 1;
        break;
      case "queued":
      case "running":
      case "waiting_for_approval": {
        // Questions left on a finished agent can no longer be answered, so
        // only live agents count as waiting on the reader.
        const questions = pendingQuestions(agent);
        const approval = agent.status === "waiting_for_approval";
        if (approval || questions > 0) {
          glance.needsYou += 1;
          glance.questions += questions;
          if (approval) glance.approvals += 1;
        } else {
          glance.working += 1;
          if (agent.status === "queued") glance.queued += 1;
        }
        break;
      }
    }
  }
  const live = activeBackgroundAgents([...agents]);
  const latest =
    live.find(
      (agent) =>
        agent.status === "waiting_for_approval" || pendingQuestions(agent) > 0,
    ) ?? live.at(0);
  if (latest) {
    glance.latest = {
      agentId: latest.agent_id,
      title: nonEmpty(latest.title) ?? "Agent",
      detail:
        latest.status === "waiting_for_approval"
          ? "Waiting for approval"
          : pendingQuestions(latest) > 0
            ? "Waiting for your answer"
            : nonEmpty(latest.current_tool) ?? nonEmpty(latest.progress),
    };
  }
  return glance;
}

export function summarizeAttention(queue: AttentionQueue): AttentionGlance {
  return {
    waiting: Math.max(queue.outstanding, queue.waiting.length),
    blocking: queue.waiting.filter((entry) => entry.priority === "blocking")
      .length,
    defaulted: silentDefaults(queue).length,
  };
}

const plural = (count: number, one: string, many: string) =>
  count === 1 ? one : many;

/** Non-zero outcome groups in reading priority: what needs you comes first. */
export function glanceParts(glance: AgentGlance): GlancePart[] {
  const parts: GlancePart[] = [
    {
      kind: "needs_you",
      count: glance.needsYou,
      label: plural(glance.needsYou, "needs you", "need you"),
    },
    { kind: "working", count: glance.working, label: "working" },
    { kind: "failed", count: glance.failed, label: "failed" },
    { kind: "review", count: glance.review, label: "to review" },
    { kind: "done", count: glance.done, label: "done" },
    { kind: "stopped", count: glance.stopped, label: "stopped" },
  ];
  return parts.filter((part) => part.count > 0);
}

export function agentCountLabel(total: number): string {
  return `${total} ${plural(total, "agent", "agents")}`;
}

/** One sentence for assistive tech and tooltips; mirrors the visible chips. */
export function glanceDescription(glance: AgentGlance): string {
  const parts = glanceParts(glance).map(
    (part) => `${part.count} ${part.label}`,
  );
  const blockers = [
    glance.approvals > 0
      ? `${glance.approvals} ${plural(
          glance.approvals,
          "approval",
          "approvals",
        )} pending`
      : null,
    glance.questions > 0
      ? `${glance.questions} ${plural(
          glance.questions,
          "question",
          "questions",
        )} unanswered`
      : null,
  ].filter((part): part is string => part !== null);
  return [agentCountLabel(glance.total), ...parts, ...blockers].join(", ");
}

export function attentionDescription(attention: AttentionGlance): string {
  const parts = [
    `${attention.waiting} ${plural(
      attention.waiting,
      "question",
      "questions",
    )} waiting`,
    attention.blocking > 0 ? `${attention.blocking} blocking` : null,
    attention.defaulted > 0
      ? `${attention.defaulted} answered by timeout`
      : null,
  ].filter((part): part is string => part !== null);
  return parts.join(", ");
}

/** The strip earns its row only when there is agent work or a waiting question. */
export function isGlanceRelevant(
  glance: AgentGlance,
  attention: AttentionGlance | null,
): boolean {
  return glance.total > 0 || (attention?.waiting ?? 0) > 0;
}
