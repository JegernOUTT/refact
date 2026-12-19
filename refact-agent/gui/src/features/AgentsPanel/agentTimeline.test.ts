import { describe, expect, test } from "vitest";

import type { BackgroundAgentSummary } from "../../services/refact/types";
import {
  buildAgentDigest,
  buildAgentTimeline,
  countTimelineFilters,
  digestCountsText,
  filterTimeline,
  timelineWatermark,
} from "./agentTimeline";

function agent(
  id: string,
  overrides: Partial<BackgroundAgentSummary> = {},
): BackgroundAgentSummary {
  return {
    agent_id: id,
    parent_chat_id: "parent",
    child_chat_id: `${id}-chat`,
    kind: "subagent",
    status: "running",
    title: id,
    progress: null,
    step_count: 0,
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

const at = (minute: number) =>
  `2026-08-31T10:${String(minute).padStart(2, "0")}:00Z`;
const ms = (minute: number) => Date.parse(at(minute));

describe("buildAgentTimeline", () => {
  test("derives milestones only from recorded times, newest first", () => {
    const done = agent("done", {
      status: "completed",
      started_at: at(1),
      finished_at: at(9),
      result_summary: "## Fixed the race\nMore detail",
      edited_files: ["a.ts"],
      merge_status: "merged",
    });
    const asking = agent("asking", {
      started_at: at(2),
      last_activity: at(8),
      current_tool: "shell: npx vitest --run",
      progress: "Writing tests",
      questions: [
        { id: "q1", text: "Which port?", asked_at: at(5) },
        {
          id: "q2",
          text: "Keep logs?",
          asked_at: at(3),
          answer: "yes",
          answered_at: at(4),
        },
      ],
    });
    const untimed = agent("queued", { status: "queued" });
    const milestones = buildAgentTimeline([untimed, asking, done]);

    expect(
      milestones.map((milestone) => [
        milestone.agentId,
        milestone.kind,
        milestone.at,
      ]),
    ).toEqual([
      ["done", "completed", ms(9)],
      ["asking", "last_active", ms(8)],
      ["asking", "question_asked", ms(5)],
      ["asking", "question_answered", ms(4)],
      ["asking", "question_asked", ms(3)],
      ["asking", "started", ms(2)],
      ["done", "started", ms(1)],
    ]);
    expect(milestones.some((milestone) => milestone.agentId === "queued")).toBe(
      false,
    );
    const completed = milestones[0];
    expect(completed).toMatchObject({
      label: "Completed",
      detail: "1 file · Merged",
      claim: "Fixed the race",
      basis: "observed",
      childChatId: "done-chat",
    });
    expect(milestones[1]).toMatchObject({
      label: "Last active",
      detail: "Running tests · npx vitest --run",
      claim: "Writing tests",
      digest: false,
    });
    expect(milestones[2].filters).toContain("needs_you");
    expect(milestones[4].filters).not.toContain("needs_you");
  });

  test("classifies outcomes into results and problems", () => {
    const milestones = buildAgentTimeline([
      agent("ok", { status: "completed", finished_at: at(1) }),
      agent("conflict", {
        status: "completed",
        finished_at: at(2),
        merge_status: "conflict",
        conflict_summary: "a.ts",
      }),
      agent("failed", {
        status: "failed",
        finished_at: at(3),
        error: "Boom\nstack",
      }),
      agent("cancelled", { status: "cancelled", finished_at: at(4) }),
      agent("interrupted", { status: "interrupted", finished_at: at(5) }),
      agent("reopened", { status: "running", finished_at: at(6) }),
      agent("handoff", {
        status: "completed",
        handoff: {
          sufficiency: "gaps_reported",
          source: "agent",
          claimed_by: "agent",
          claimed_at_ms: ms(7),
          gaps: [
            { category: "missing_file", detail: "x" },
            { category: "other", detail: "y" },
          ],
          notes: [],
        },
      }),
    ]);
    const byAgent = Object.fromEntries(
      milestones.map((milestone) => [milestone.agentId, milestone]),
    );
    expect(byAgent.failed).toMatchObject({ label: "Failed", detail: "Boom" });
    expect(byAgent.reopened.label).toBe("Previous run ended");
    expect(byAgent.handoff).toMatchObject({
      kind: "handoff",
      basis: "reported",
      claim: "2 brief gaps reported",
    });
    expect(
      filterTimeline(milestones, "problems").map((m) => m.agentId),
    ).toEqual(["interrupted", "cancelled", "failed", "conflict"]);
    expect(filterTimeline(milestones, "results").map((m) => m.agentId)).toEqual(
      ["handoff", "conflict", "ok"],
    );
    expect(countTimelineFilters(milestones)).toEqual({
      all: 7,
      needs_you: 0,
      results: 3,
      problems: 4,
    });
  });

  test("ignores unparsable times instead of guessing", () => {
    expect(
      buildAgentTimeline([
        agent("bad", { started_at: "yesterday", finished_at: "" }),
      ]),
    ).toEqual([]);
  });
});

describe("buildAgentDigest", () => {
  const agents = [
    agent("old", {
      status: "completed",
      started_at: at(1),
      finished_at: at(2),
    }),
    agent("new", {
      status: "failed",
      started_at: at(3),
      finished_at: at(6),
      error: "Exit 1",
    }),
    agent("waiting", {
      started_at: at(4),
      last_activity: at(7),
      questions: [{ id: "q", text: "Proceed?", asked_at: at(5) }],
    }),
    agent("approval", { status: "waiting_for_approval" }),
  ];
  const milestones = buildAgentTimeline(agents);

  test("treats everything as unseen until the user marks read", () => {
    const digest = buildAgentDigest(agents, milestones, null);
    expect(digest.reviewed).toBe(false);
    expect(digest.unseen.every((milestone) => milestone.digest)).toBe(true);
    expect(digest.counts).toEqual({
      finished: 1,
      failed: 1,
      cancelled: 0,
      questions: 1,
      handoffs: 0,
      started: 3,
    });
    expect(digestCountsText(digest.counts)).toEqual([
      "1 finished",
      "1 failed",
      "1 question",
      "3 started",
    ]);
    expect(digest.watermark).toBe(ms(7));
  });

  test("only shows milestones after the cursor while current blockers stay visible", () => {
    const digest = buildAgentDigest(agents, milestones, ms(4));
    expect(digest.reviewed).toBe(true);
    expect(
      digest.unseen.map((milestone) => [milestone.agentId, milestone.kind]),
    ).toEqual([
      ["new", "failed"],
      ["waiting", "question_asked"],
    ]);
    expect([...digest.unseenAgentIds].sort()).toEqual(["new", "waiting"]);
    expect(digest.waiting).toEqual([
      {
        agentId: "waiting",
        title: "waiting",
        reason: "Waiting for your answer",
      },
      {
        agentId: "approval",
        title: "approval",
        reason: "Waiting for approval",
      },
    ]);
  });

  test("marking read at the watermark clears every unseen milestone", () => {
    const watermark = timelineWatermark(milestones);
    const digest = buildAgentDigest(agents, milestones, watermark);
    expect(digest.unseen).toEqual([]);
    expect(digest.waiting).toHaveLength(2);
  });

  test("has no watermark when nothing is recorded", () => {
    expect(timelineWatermark([])).toBeNull();
    expect(buildAgentDigest([], [], null)).toMatchObject({
      unseen: [],
      waiting: [],
      watermark: null,
    });
  });
});
