import { describe, expect, test } from "vitest";

import type { BackgroundAgentSummary } from "../../services/refact/types";
import {
  agentBlocker,
  agentEvidence,
  describeToolActivity,
  formatRelativeTime,
  parseDiffStat,
  reportedProgress,
  summarizeAgent,
} from "./agentActivity";

function agent(
  overrides: Partial<BackgroundAgentSummary> = {},
): BackgroundAgentSummary {
  return {
    agent_id: "a1",
    parent_chat_id: "parent",
    child_chat_id: "child",
    kind: "subagent",
    status: "running",
    title: "Subagent: Fix the flaky test",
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

describe("describeToolActivity", () => {
  test.each([
    [
      "cat: src/features/AgentsPanel/AgentTreeNode.tsx",
      "read",
      "Reading",
      "AgentTreeNode.tsx",
    ],
    [
      "update_textdoc: refact-agent/gui/src/App.tsx",
      "edit",
      "Editing",
      "App.tsx",
    ],
    ["t_patch: src\\\\lib\\\\main.rs", "edit", "Editing", "main.rs"],
    [
      "search_pattern: useAgentRosterGuard",
      "search",
      "Searching code",
      "useAgentRosterGuard",
    ],
    [
      "shell: npx vitest --run src/features",
      "test",
      "Running tests",
      "npx vitest --run src/features",
    ],
    [
      "shell: cargo test -p refact-agents-core",
      "test",
      "Running tests",
      "cargo test -p refact-agents-core",
    ],
    ["shell: npx tsc --noEmit", "check", "Checking code", "npx tsc --noEmit"],
    ["shell: npm run build", "build", "Building", "npm run build"],
    ["shell: git status --short", "git", "Using git", "git status --short"],
    ["shell: ls tests/fixtures", "run", "Running command", "ls tests/fixtures"],
    [
      'python: r = await progress_report(status_line="E…',
      "python",
      "Running Python",
      'r = await progress_report(status_line="E…',
    ],
    ["subagent", "delegate", "Delegating work", null],
    ["wait", "wait", "Waiting", null],
    ["ask_questions: Which model?", "ask", "Asking a question", "Which model?"],
    ["web_search: vitest radio", "web", "Searching the web", "vitest radio"],
    ["functions.cat: a/b.ts", "read", "Reading", "b.ts"],
    [
      "mcp_github_create_issue: bug",
      "tool",
      "Using MCP Github Create Issue",
      "bug",
    ],
  ])("%s → %s", (raw, category, label, detail) => {
    const activity = describeToolActivity(raw);
    expect(activity).toMatchObject({ category, label, detail, raw });
  });

  test("keeps the untrimmed engine preview for tooltips and the normalized tool", () => {
    expect(describeToolActivity("t_patch: a/very/deep/file.ts")).toMatchObject({
      tool: "update_textdoc",
      fullDetail: "a/very/deep/file.ts",
      detail: "file.ts",
    });
  });

  test("edits without a preview read as editing files", () => {
    expect(describeToolActivity("update_textdoc")?.label).toBe("Editing files");
  });

  test("returns null for empty values and degrades malformed values without inventing a tool", () => {
    expect(describeToolActivity(null)).toBeNull();
    expect(describeToolActivity("   ")).toBeNull();
    expect(describeToolActivity("not a tool name")).toMatchObject({
      category: "tool",
      label: "Working",
      detail: "not a tool name",
    });
  });
});

describe("agent supervision summary", () => {
  test("engine step markers are not treated as the agent's claims", () => {
    expect(reportedProgress(agent({ progress: "step 12" }))).toBeNull();
    expect(reportedProgress(agent({ progress: "Wiring the digest" }))).toBe(
      "Wiring the digest",
    );
  });

  test("a running agent leads with semantic activity and keeps raw tool data out of the headline", () => {
    const summary = summarizeAgent(
      agent({
        current_tool: "update_textdoc: src/App.tsx",
        progress: "Adding the timeline",
        model: "claude-opus",
        tokens_used: 12_000,
        cost_usd: 0.5,
      }),
    );
    expect(summary.title).toBe("Fix the flaky test");
    expect(summary.headline).toEqual({
      label: "Editing",
      tone: "accent",
      detail: "App.tsx",
      title: "src/App.tsx",
    });
    expect(summary.reportedProgress).toBe("Adding the timeline");
    expect(JSON.stringify(summary.headline)).not.toContain("update_textdoc");
    expect(JSON.stringify(summary.evidence)).not.toMatch(/opus|12000|0\.5/u);
    expect(summary.usage).toEqual({
      model: "claude-opus",
      tokens: 12_000,
      costUsd: 0.5,
    });
  });

  test("open questions outrank the current tool and show the question", () => {
    const summary = summarizeAgent(
      agent({
        current_tool: "cat: a.ts",
        questions: [
          { id: "q1", text: "Which model?\nDetails follow" },
          { id: "q2", text: "Answered", answer: "yes" },
          { id: "q3", text: "Second open" },
        ],
      }),
    );
    expect(summary.blocker).toMatchObject({
      kind: "question",
      label: "Waiting for 2 answers",
      detail: "Which model?\nDetails follow",
    });
    expect(summary.headline).toMatchObject({
      label: "Waiting for 2 answers",
      detail: "Which model?",
      tone: "warning",
    });
  });

  test.each<[Partial<BackgroundAgentSummary>, string | null, string | null]>([
    [{ status: "waiting_for_approval" }, "approval", null],
    [{ status: "failed", error: "Boom" }, "failed", "Boom"],
    [{ status: "interrupted" }, "interrupted", null],
    [
      {
        status: "completed",
        merge_status: "conflict",
        conflict_summary: "a.ts",
      },
      "conflict",
      "a.ts",
    ],
    [{ status: "completed", conflict_summary: "b.ts" }, "conflict", "b.ts"],
    [{ status: "completed", merge_status: "failed" }, "merge_failed", null],
    [
      {
        status: "completed",
        deliverable_status: {
          check: "sections",
          met: false,
          missing_sections: ["Evidence"],
          evidence_missing: true,
        },
      },
      "report_unmet",
      "Missing Evidence · Evidence section missing",
    ],
    [{ status: "running", error: "Transient" }, "error", "Transient"],
    [{ status: "completed", merge_status: "merged" }, null, null],
    [{ status: "cancelled" }, null, null],
  ])("blocker for %j", (overrides, kind, detail) => {
    const blocker = agentBlocker(agent(overrides));
    expect(blocker?.kind ?? null).toBe(kind);
    expect(blocker?.detail ?? null).toBe(detail);
  });

  test("terminal agents never report a live activity even when a stale tool is recorded", () => {
    const summary = summarizeAgent(
      agent({ status: "completed", current_tool: "shell: npm test" }),
    );
    expect(summary.activity).toBeNull();
    expect(summary.headline).toMatchObject({
      label: "Completed",
      detail: null,
    });
  });

  test("observed evidence comes first and only reports recorded facts", () => {
    const facts = agentEvidence(
      agent({
        status: "completed",
        edited_files: ["a.ts", "b.ts"],
        diff_summary:
          " a.ts | 3 ++-\n b.ts | 2 +-\n 2 files changed, 3 insertions(+), 2 deletions(-)",
        merge_status: "merged",
        deliverable_status: {
          check: "sections",
          met: true,
          missing_sections: [],
          evidence_missing: false,
        },
        step_count: 7,
        handoff: {
          sufficiency: "gaps_reported",
          source: "agent",
          claimed_by: "agent",
          claimed_at_ms: 1,
          gaps: [{ category: "missing_file", detail: "retry.rs" }],
          notes: [],
        },
      }),
    );
    expect(facts.map((fact) => [fact.key, fact.value, fact.basis])).toEqual([
      ["files", "2 files · +3 −2", "observed"],
      ["merge", "Merged", "observed"],
      ["report-check", "Report check passed", "observed"],
      ["steps", "7 steps", "observed"],
      ["handoff", "1 brief gap", "reported"],
    ]);
    expect(facts[2].title).toContain("not whether the work is correct");
  });

  test("no evidence is invented for agents without a worktree or recorded facts", () => {
    expect(agentEvidence(agent({ status: "completed" }))).toEqual([]);
  });

  test("parses the git diff --stat summary line", () => {
    expect(parseDiffStat(" 1 file changed, 1 insertion(+)")).toEqual({
      files: 1,
      insertions: 1,
      deletions: null,
    });
    expect(parseDiffStat("Five files changed")).toBeNull();
    expect(parseDiffStat(null)).toBeNull();
  });
});

describe("formatRelativeTime", () => {
  const now = Date.parse("2026-08-31T12:00:00Z");
  test.each([
    [now - 10_000, "just now"],
    [now + 60_000, "just now"],
    [now - 5 * 60_000, "5m ago"],
    [now - 3 * 3_600_000, "3h ago"],
    [now - 2 * 86_400_000, "2d ago"],
  ])("%d → %s", (at, expected) => {
    expect(formatRelativeTime(at, now)).toBe(expected);
  });

  test("falls back to a calendar date after a week", () => {
    const at = now - 30 * 86_400_000;
    expect(formatRelativeTime(at, now)).toBe(new Date(at).toLocaleDateString());
  });
});
