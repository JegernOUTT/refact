import { describe, expect, it } from "vitest";
import type { BackgroundAgentSummary } from "../../services/refact/types";
import type {
  AttentionEntry,
  AttentionQueue,
} from "../../services/refact/attentionTypes";
import {
  attentionDescription,
  glanceDescription,
  glanceParts,
  isGlanceRelevant,
  summarizeAgents,
  summarizeAttention,
} from "./agentGlance";

function agent(
  id: string,
  overrides: Partial<BackgroundAgentSummary> = {},
): BackgroundAgentSummary {
  return {
    agent_id: id,
    parent_chat_id: "lead",
    child_chat_id: `child-${id}`,
    kind: "subagent",
    status: "running",
    title: `Agent ${id}`,
    progress: null,
    step_count: 1,
    last_activity: null,
    target_files: [],
    edited_files: [],
    diff_summary: null,
    conflict_summary: null,
    result_summary: null,
    error: null,
    started_at: null,
    finished_at: null,
    change_seq: 1,
    ...overrides,
  };
}

function entry(
  id: string,
  overrides: Partial<AttentionEntry> = {},
): AttentionEntry {
  return {
    question_id: id,
    text: `Question ${id}`,
    kind: "question",
    priority: "normal",
    state: "waiting",
    rank: 1,
    rank_reason: "oldest",
    blocked_runs: 1,
    waiters: [],
    asked_by: "agent",
    merged_waiters: [],
    presented: true,
    irreversible: false,
    project: "p",
    asked_at_ms: 1,
    ...overrides,
  };
}

function queue(overrides: Partial<AttentionQueue> = {}): AttentionQueue {
  return {
    waiting: [],
    settled: [],
    outstanding: 0,
    cap: 8,
    batch_window_ms: 0,
    default_timeout_secs: 60,
    silent_defaults: 0,
    generated_at_ms: 1,
    ...overrides,
  };
}

describe("summarizeAgents", () => {
  it("separates agents blocked on the reader from agents still working", () => {
    const glance = summarizeAgents([
      agent("run", { status: "running", current_tool: "shell" }),
      agent("queue", { status: "queued" }),
      agent("approve", { status: "waiting_for_approval" }),
      agent("ask", {
        status: "running",
        questions: [
          { id: "q1", text: "Which branch?" },
          { id: "q2", text: "Answered", answer: "main" },
        ],
      }),
      agent("counted", { status: "running", pending_questions: 2 }),
    ]);
    expect(glance).toMatchObject({
      total: 5,
      needsYou: 3,
      approvals: 1,
      questions: 3,
      working: 2,
      queued: 1,
    });
  });

  it("aggregates outcomes and flags finished work that still needs review", () => {
    const glance = summarizeAgents([
      agent("ok", { status: "completed" }),
      agent("conflict", { status: "completed", merge_status: "conflict" }),
      agent("unmet", {
        status: "completed",
        deliverable_status: {
          check: "report",
          met: false,
          missing_sections: ["Evidence"],
          evidence_missing: true,
        },
      }),
      agent("bad", { status: "failed", error: "boom" }),
      agent("cancel", { status: "cancelled" }),
      agent("lost", { status: "interrupted" }),
      // Questions left on a finished agent cannot be answered any more.
      agent("stale", { status: "completed", pending_questions: 4 }),
    ]);
    expect(glance).toMatchObject({
      total: 7,
      done: 4,
      review: 2,
      failed: 1,
      stopped: 2,
      needsYou: 0,
      questions: 0,
      working: 0,
      latest: null,
    });
    expect(glanceParts(glance).map((part) => part.kind)).toEqual([
      "failed",
      "review",
      "done",
      "stopped",
    ]);
  });

  it("reports the agent waiting on the reader before the most recent worker", () => {
    const glance = summarizeAgents([
      agent("recent", {
        status: "running",
        last_activity: "2025-01-02T00:00:00Z",
        current_tool: "patch",
      }),
      agent("blocked", {
        status: "waiting_for_approval",
        last_activity: "2025-01-01T00:00:00Z",
        title: "Deploy",
      }),
    ]);
    expect(glance.latest).toEqual({
      agentId: "blocked",
      title: "Deploy",
      detail: "Waiting for approval",
    });
    const working = summarizeAgents([
      agent("old", {
        last_activity: "2025-01-01T00:00:00Z",
        progress: "reading",
      }),
      agent("new", {
        last_activity: "2025-01-02T00:00:00Z",
        current_tool: "  ",
        progress: "step: tests",
      }),
    ]);
    expect(working.latest).toEqual({
      agentId: "new",
      title: "Agent new",
      detail: "step: tests",
    });
  });

  it("describes counts in reading priority with pluralisation", () => {
    const glance = summarizeAgents([
      agent("a", { status: "waiting_for_approval" }),
      agent("b", { status: "running", pending_questions: 1 }),
      agent("c", { status: "completed" }),
    ]);
    expect(glanceParts(glance)).toEqual([
      { kind: "needs_you", count: 2, label: "need you" },
      { kind: "done", count: 1, label: "done" },
    ]);
    expect(glanceDescription(glance)).toBe(
      "3 agents, 2 need you, 1 done, 1 approval pending, 1 question unanswered",
    );
  });
});

describe("summarizeAttention", () => {
  it("counts waiting, blocking and silently defaulted questions", () => {
    const attention = summarizeAttention(
      queue({
        waiting: [
          entry("w1", { priority: "blocking" }),
          entry("w2"),
          entry("w3", { priority: "low" }),
        ],
        outstanding: 3,
        settled: [
          entry("d1", { state: "defaulted", default_used: "yes" }),
          entry("a1", { state: "answered" }),
        ],
      }),
    );
    expect(attention).toEqual({ waiting: 3, blocking: 1, defaulted: 1 });
    expect(attentionDescription(attention)).toBe(
      "3 questions waiting, 1 blocking, 1 answered by timeout",
    );
  });

  it("trusts the engine's outstanding count when the page is shorter", () => {
    expect(
      summarizeAttention(queue({ waiting: [entry("w1")], outstanding: 5 }))
        .waiting,
    ).toBe(5);
  });
});

describe("isGlanceRelevant", () => {
  it("needs agent work or a waiting question", () => {
    const none = summarizeAgents([]);
    expect(isGlanceRelevant(none, null)).toBe(false);
    expect(
      isGlanceRelevant(none, { waiting: 0, blocking: 0, defaulted: 3 }),
    ).toBe(false);
    expect(
      isGlanceRelevant(none, { waiting: 1, blocking: 0, defaulted: 0 }),
    ).toBe(true);
    expect(
      isGlanceRelevant(
        summarizeAgents([agent("done", { status: "completed" })]),
        null,
      ),
    ).toBe(true);
  });
});
