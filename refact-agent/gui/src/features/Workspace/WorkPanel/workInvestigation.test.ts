import { describe, expect, it } from "vitest";
import type { TaskBoard } from "../../../services/refact/tasks";
import type { WorktreeInspection } from "../../../services/refact/worktrees";
import { workFixture } from "../../../services/refact/workFixtures";
import type {
  WorkRow,
  WorkWaitGraph,
} from "../../../services/refact/workTypes";
import {
  activityTimeline,
  ageAtSnapshot,
  causalRootCandidates,
  evidenceLadder,
  fileMatrix,
  filterCounts,
  matchesFilter,
  matchesSearch,
  repoRelativePath,
  sharedFilesByRow,
  spawnForest,
  waitLinks,
  workOutcome,
} from "./workInvestigation";

const base = workFixture.rows[0];
const wt = (id: string, path: string, branch?: string) => ({
  id,
  kind: "worktree" as const,
  project: "project",
  path,
  branch,
});
const row = (id: string, patch: Partial<WorkRow> = {}): WorkRow => ({
  ...base,
  key: { runtime: "trajectory", id },
  title: `Work ${id}`,
  chat_id: id,
  ...patch,
});

describe("workOutcome", () => {
  it("leads with what happened instead of repeating the state name", () => {
    const states = [
      "queued",
      "running",
      "parked",
      "waiting_user",
      "idle",
      "completed",
      "failed",
      "cancelled",
      "interrupted",
      "closed",
      "unknown",
    ] as const;
    for (const state of states) {
      const { headline } = workOutcome(row("a", { state }));
      expect(headline.toLowerCase()).not.toBe(state.replace("_", " "));
    }
    expect(workOutcome(row("a", { state: "completed" })).headline).toContain(
      "not proof of verification",
    );
  });

  it("names the running tool only for visible rows and picks a tone", () => {
    expect(
      workOutcome(row("a", { state: "running", current_tool: "shell" })),
    ).toEqual({ headline: "In progress · using shell", tone: "accent" });
    expect(
      workOutcome(
        row("a", {
          state: "running",
          current_tool: "shell",
          disclosure: "withheld",
        }),
      ).headline,
    ).toBe("In progress");
    expect(workOutcome(row("a", { state: "failed" })).tone).toBe("danger");
    expect(workOutcome(row("a", { state: "idle", attention: true })).tone).toBe(
      "warning",
    );
  });
});

describe("filters and search", () => {
  const rows = [
    row("run", { state: "running" }),
    row("fail", { state: "failed", attention: true }),
    row("park", { state: "parked" }),
    row("done", { state: "completed" }),
    row("lost", { state: "unknown" }),
  ];
  it("counts every group and keeps unknown rows only under All", () => {
    expect(filterCounts(rows)).toEqual({
      all: 5,
      attention: 1,
      active: 1,
      waiting: 1,
      finished: 1,
      failed: 1,
    });
    expect(matchesFilter(rows[4], "waiting")).toBe(false);
    expect(matchesFilter(rows[4], "all")).toBe(true);
  });

  it("matches every term across title, branch, tool and file paths", () => {
    const target = row("x", {
      title: "Refactor parser",
      current_tool: "apply_patch",
      root: wt("w1", "/wt/one", "feature/parser"),
      observed_files: ["/wt/one/src/parser.ts"],
    });
    expect(matchesSearch(target, "parser feature/")).toBe(true);
    expect(matchesSearch(target, "  APPLY_patch ")).toBe(true);
    expect(matchesSearch(target, "src/parser.ts")).toBe(true);
    expect(matchesSearch(target, "parser lexer")).toBe(false);
    expect(matchesSearch(target, "")).toBe(true);
  });

  it("never searches content a withheld row must not disclose", () => {
    const withheld = row("w", {
      title: "secret plan",
      disclosure: "withheld",
      declared_files: ["/secret/file.ts"],
    });
    expect(matchesSearch(withheld, "secret")).toBe(false);
    expect(matchesSearch(withheld, "board agent")).toBe(true);
  });
});

describe("repoRelativePath", () => {
  it("relativizes inside the checkout and keeps outside paths absolute", () => {
    const root = wt("w1", "/wt/one/");
    expect(repoRelativePath("/wt/one/src/a.ts", root)).toBe("src/a.ts");
    expect(repoRelativePath("./src/a.ts", root)).toBe("src/a.ts");
    expect(repoRelativePath("/wt/onex/src/a.ts", root)).toBeNull();
    expect(repoRelativePath("/tmp/a.ts", root)).toBeNull();
    expect(repoRelativePath("C:\\repo\\src\\a.ts", wt("w", "C:\\repo"))).toBe(
      "src/a.ts",
    );
    expect(
      repoRelativePath("/x/a.ts", { ...root, path: undefined }),
    ).toBeNull();
  });
});

describe("fileMatrix", () => {
  it("lines up separate worktrees by repository path without calling it a file conflict", () => {
    const matrix = fileMatrix([
      row("a", {
        root: wt("w1", "/wt/one", "a"),
        observed_files: ["/wt/one/src/shared.ts"],
      }),
      row("b", {
        root: wt("w2", "/wt/two", "b"),
        observed_files: ["/wt/two/src/shared.ts"],
        observed_reads: ["/wt/two/src/only-b.ts"],
      }),
    ]);
    const [shared, single] = matrix.entries;
    expect(shared).toMatchObject({
      display: "src/shared.ts",
      relative: true,
      crossCheckout: true,
      physical: false,
      writers: 2,
    });
    expect(single).toMatchObject({
      display: "src/only-b.ts",
      crossCheckout: false,
      physical: false,
    });
    expect(sharedFilesByRow(matrix)).toEqual(
      new Map([
        ["trajectory:a", 1],
        ["trajectory:b", 1],
      ]),
    );
  });

  it("reports one file on disk touched twice in the same checkout as physical", () => {
    const project = { ...base.root, path: "/project" };
    const matrix = fileMatrix([
      row("reader", { root: project, observed_reads: ["/project/src/a.ts"] }),
      row("writer", {
        root: project,
        declared_files: ["src/a.ts"],
        observed_files: ["/project/src/a.ts"],
      }),
    ]);
    expect(matrix.entries).toHaveLength(1);
    const [entry] = matrix.entries;
    expect(entry.physical).toBe(true);
    expect(entry.crossCheckout).toBe(false);
    expect(entry.writers).toBe(1);
    expect(entry.touchers.map((toucher) => toucher.access)).toEqual([
      { intends: false, read: true, wrote: false },
      { intends: true, read: false, wrote: true },
    ]);
  });

  it("compares paths outside any checkout exactly and as the same file", () => {
    const matrix = fileMatrix([
      row("a", { root: wt("w1", "/wt/one"), observed_reads: ["/tmp/cache"] }),
      row("b", { root: wt("w2", "/wt/two"), observed_files: ["/tmp/cache"] }),
    ]);
    expect(matrix.entries[0]).toMatchObject({
      display: "/tmp/cache",
      relative: false,
      physical: true,
      crossCheckout: false,
    });
  });

  it("excludes withheld rows and counts rows without recorded files", () => {
    const matrix = fileMatrix([
      row("hidden", {
        disclosure: "withheld",
        observed_files: ["/project/leak.ts"],
      }),
      row("quiet"),
    ]);
    expect(matrix).toEqual({
      entries: [],
      withheldRows: 1,
      rowsWithoutActivity: 1,
    });
  });
});

describe("relations", () => {
  it("nests spawned work under a parent on the page and flags off-page parents", () => {
    const forest = spawnForest([
      row("parent"),
      row("child", { parent_chat_id: "parent" }),
      row("grandchild", { parent_chat_id: "child" }),
      row("orphan", { parent_chat_id: "elsewhere" }),
    ]);
    expect(forest.links).toBe(2);
    expect(forest.roots.map((node) => node.row.key.id)).toEqual([
      "parent",
      "orphan",
    ]);
    expect(forest.roots[0].children[0].children[0].row.key.id).toBe(
      "grandchild",
    );
    expect(forest.roots[1].parentOffPage).toBe(true);
  });

  it("keeps a recorded parent cycle reachable without recursing forever", () => {
    const forest = spawnForest([
      row("a", { parent_chat_id: "b" }),
      row("b", { parent_chat_id: "a" }),
    ]);
    expect(forest.roots).toHaveLength(1);
    expect(forest.roots[0].children.map((node) => node.row.key.id)).toEqual([
      "b",
    ]);
  });

  it("names both ends of a wait and marks deadlock participants", () => {
    const run = (id: string) => ({
      work: { runtime: "trajectory", id },
      attempt: 1,
    });
    const graph: WorkWaitGraph = {
      nodes: [],
      edges: [
        {
          from: run("a"),
          to: { run: run("b") },
          kind: "agent_wait",
          detail: "",
        },
        { from: run("b"), to: { run: run("a") }, kind: "child", detail: "" },
        {
          from: run("a"),
          to: { run: run("gone") },
          kind: "capacity",
          detail: "",
        },
        { from: run("b"), to: "user", kind: "question", detail: "" },
      ],
      withheld_nodes: 0,
      deadlock: {
        participants: [run("a"), run("b")],
        cycle: [],
        closing_edge: {
          from: run("b"),
          to: { run: run("a") },
          kind: "child",
          detail: "",
        },
        attempts: 2,
      },
    };
    const links = waitLinks(graph, [row("a"), row("b")]);
    expect(links.map((link) => link.to?.title ?? link.external)).toEqual([
      "Work b",
      "Work a",
      undefined,
      "the user",
    ]);
    expect(links.map((link) => link.inDeadlock)).toEqual([
      true,
      true,
      false,
      false,
    ]);
  });
});

describe("timeline", () => {
  it("orders recorded times newest first and drops duplicate instants", () => {
    const entries = activityTimeline([
      row("a", { updated_at_ms: 5_000, last_activity_at: 5_000 }),
      row("b", {
        updated_at_ms: 9_000,
        last_progress_at: 7_000,
        last_activity_at: null,
      }),
    ]);
    expect(entries.map((entry) => [entry.row.key.id, entry.label])).toEqual([
      ["b", "Recorded as Queued"],
      ["b", "Progress recorded"],
      ["a", "Recorded as Queued"],
    ]);
  });

  it("measures age against the snapshot, never the wall clock", () => {
    expect(ageAtSnapshot(100_000, 130_000)).toBe("at snapshot");
    expect(ageAtSnapshot(0, 5 * 60_000)).toBe("5 min before snapshot");
    expect(ageAtSnapshot(0, 3 * 3_600_000)).toBe("3 h before snapshot");
    expect(ageAtSnapshot(0, 72 * 3_600_000)).toBe("3 d before snapshot");
    expect(ageAtSnapshot(10_000, 0)).toBe("at snapshot");
  });
});

describe("evidenceLadder", () => {
  const board = (patch: Partial<TaskBoard> = {}): TaskBoard => ({
    schema_version: 1,
    rev: 3,
    columns: [],
    cards: [],
    ...patch,
  });
  const card = {
    id: "card-1",
    title: "Card",
    column: "done",
    priority: "P1",
    depends_on: [],
    instructions: "",
    assignee: null,
    agent_chat_id: null,
    status_updates: [],
    final_report: null,
    created_at: "",
    started_at: null,
    completed_at: null,
    target_files: [],
  };
  const statuses = (steps: ReturnType<typeof evidenceLadder>) =>
    Object.fromEntries(steps.map((step) => [step.id, step.status]));

  it("uses only the row when nothing else applies and never claims verification", () => {
    const steps = evidenceLadder(
      row("plain", { state: "completed" }),
      { state: "not_board" },
      { state: "not_worktree" },
    );
    expect(statuses(steps)).toEqual({
      intent: "missing",
      activity: "unknown",
      run: "recorded",
    });
    expect(steps.find((step) => step.id === "run")?.detail).toContain(
      "not verification",
    );
  });

  it("separates the agent claim from the verifier, review and finalization", () => {
    const loaded = board({
      cards: [
        {
          ...card,
          final_report_structured: { success: true },
          verifier_report: {
            passed: true,
            classification: "passed",
            command_results: [],
          },
        },
      ],
      review_attestations: {
        "card-1": {
          reviewer_chat_id: "reviewer",
          reviewed_at: "2025-01-01T00:00:00Z",
          report: {},
        },
      },
    });
    const steps = evidenceLadder(
      row("board", {
        declared_files: ["src/a.ts"],
        observed_files: ["/project/src/a.ts"],
      }),
      { state: "loaded", board: loaded, card: loaded.cards[0] },
      { state: "not_worktree" },
    );
    expect(statuses(steps)).toEqual({
      intent: "recorded",
      activity: "recorded",
      run: "pending",
      report: "recorded",
      verifier: "passed",
      review: "recorded",
      finalized: "missing",
    });
    expect(steps.find((step) => step.id === "report")?.detail).toContain(
      "not independent verification",
    );
  });

  it("does not read an unavailable verifier or an unloaded board as a failure", () => {
    const loaded = board({
      cards: [
        {
          ...card,
          verifier_report: { passed: false, classification: "unavailable" },
        },
      ],
    });
    expect(
      statuses(
        evidenceLadder(
          row("x"),
          { state: "loaded", board: loaded, card: loaded.cards[0] },
          { state: "not_worktree" },
        ),
      ).verifier,
    ).toBe("unknown");
    const unloaded = evidenceLadder(
      row("x"),
      { state: "not_loaded" },
      { state: "not_loaded" },
    );
    expect(
      unloaded
        .filter((step) => step.id !== "intent" && step.id !== "activity")
        .filter((step) => step.id !== "run")
        .map((step) => step.status),
    ).toEqual(["unknown", "unknown", "unknown", "unknown", "unknown"]);
  });

  it("reports merge state only from the worktree inventory", () => {
    const worktree = {
      id: "w1",
      branch_merged: true,
      base_branch: "main",
      conflicted: false,
      changed_files: 1,
      committed_files: 1,
      staged_files: 0,
      unstaged_files: 0,
      untracked_files: 0,
      status: {
        path_exists: true,
        is_git_worktree: true,
        dirty: false,
        staged_count: 0,
        unstaged_count: 0,
        untracked_count: 0,
      },
    } as WorktreeInspection;
    const merge = (value: Partial<WorktreeInspection> | undefined) =>
      evidenceLadder(
        row("x"),
        { state: "not_board" },
        {
          state: "loaded",
          worktree: value && { ...worktree, ...value },
        },
      ).find((step) => step.id === "merge");
    expect(merge({})).toMatchObject({
      status: "recorded",
      detail:
        "Branch tip is in its base (main). Target verification is separate.",
    });
    for (const dirty of [
      { staged_files: 1 },
      { unstaged_files: 2 },
      { untracked_files: 1 },
      { status: { ...worktree.status, dirty: true } },
    ]) {
      expect(merge(dirty)?.status).toBe("pending");
      expect(merge(dirty)?.detail).toContain("uncommitted");
    }
    expect(merge({ committed_files: 0, changed_files: 0 })?.status).toBe(
      "unknown",
    );
    expect(merge({ stale: true })?.status).toBe("unknown");
    expect(merge({ status: undefined })?.status).toBe("unknown");
    for (const incomplete of [
      { error: "diff failed" },
      { path_exists: false },
      { stale: true },
      { deleted: true },
      { dirty: undefined },
      { untracked_count: undefined },
    ]) {
      const status = {
        ...worktree.status,
        ...incomplete,
      } as WorktreeInspection["status"];
      expect(merge({ status })?.status).toBe("unknown");
    }
    expect(
      merge({ status: { ...worktree.status, staged_count: 1 } })?.status,
    ).toBe("pending");
    expect(merge({ branch_merged: false, changed_files: 2 })?.status).toBe(
      "pending",
    );
    expect(merge({ conflicted: true })?.status).toBe("failed");
    expect(merge({ branch_merged: null })?.status).toBe("unknown");
    expect(merge(undefined)?.detail).toContain("not in the registered");
  });
});

describe("causalRootCandidates", () => {
  it("offers only the engine's spawn and completion roots", () => {
    expect(causalRootCandidates(row("solo", { chat_id: "solo" }))).toEqual([]);
    expect(
      causalRootCandidates(row("child", { parent_chat_id: "parent" })),
    ).toEqual(["spawn:child"]);
    expect(
      causalRootCandidates({
        ...row("x", { parent_chat_id: "p", chat_id: "kid" }),
        key: { runtime: "background_agent", id: "agent-7" },
      }),
    ).toEqual(["spawn:kid", "completion:agent-7"]);
  });
});
