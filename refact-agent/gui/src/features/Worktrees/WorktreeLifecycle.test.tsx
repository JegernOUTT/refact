import { beforeEach, describe, expect, test, vi } from "vitest";
import { useState } from "react";
import { http, HttpResponse } from "msw";
import { Popover } from "@radix-ui/themes";
import { setUpStore } from "../../app/store";
import { fireEvent, screen, waitFor } from "../../utils/test-utils";
import { server } from "../../utils/mockServer";
import type { Chat } from "../Chat/Thread/types";
import type {
  MergeWorktreeResponse,
  WorktreeDiffResponse,
  WorktreeListResponse,
  WorktreeMeta,
  WorktreeRecordView,
  WorktreeSyncResponse,
} from "../../services/refact";
import type {
  TaskBoard,
  TaskDetailProjection,
  TaskMeta,
} from "../../services/refact/tasks";
import { WorktreeDiffSurface } from "./WorktreeDiffSurface";
import { WorktreeDiffPanel } from "./WorktreeDiffPanel";
import { MergeWorktreeModal } from "./MergeWorktreeModal";
import { WorktreeMenu } from "./WorktreeMenu";
import { TaskWorkspace } from "../Tasks/TaskWorkspace";

import { variantParams } from "../Workspace/FilesPanel/workspaceBusFixture";
import {
  installWorktreeBus,
  inventorySnapshot,
  renderOnWorktreeBus as render,
} from "./worktreeBusTestFixture";

type JsonObject = Record<string, unknown>;

type Host = "web" | "ide" | "vscode" | "jetbrains";

function configState(host: Host = "web") {
  return {
    host,
    lspPort: 8001,
    lspUrl: "http://127.0.0.1:8001",
    apiKey: null,
    themeProps: { appearance: "dark" as const },
    features: { images: true, statistics: true, ast: true },
  };
}

function makeMeta(id = "wt-1", branch = "refact/task/T-1"): WorktreeMeta {
  return {
    id,
    kind: "chat",
    root: `/tmp/refact/${id}`,
    source_workspace_root: "/repo",
    repo_root: "/repo",
    branch,
    base_branch: "main",
    base_commit: "abc123",
    task_id: "task-1",
    card_id: "T-1",
    enforce: true,
  };
}

function makeRecord(
  id = "wt-1",
  branch = "refact/task/T-1",
  referenceCount = 1,
): WorktreeRecordView {
  const meta = makeMeta(id, branch);
  meta.reference_count = referenceCount;
  return {
    meta,
    created_at: "2026-04-30T00:00:00Z",
    updated_at: "2026-04-30T00:00:00Z",
    references: Array.from({ length: referenceCount }, (_, index) => ({
      kind: "chat",
      chat_id: index === 0 ? "chat-1" : `chat-${index + 1}`,
    })),
    reference_count: referenceCount,
    referencing_chat_ids: Array.from({ length: referenceCount }, (_, index) =>
      index === 0 ? "chat-1" : `chat-${index + 1}`,
    ),
    status: {
      path_exists: true,
      is_git_worktree: true,
      dirty: true,
      staged_count: 1,
      unstaged_count: 1,
      untracked_count: 0,
      branch,
      head_commit: "def456",
    },
  };
}

function makeDiff(id = "wt-1"): WorktreeDiffResponse {
  return {
    id,
    branch: "refact/task/T-1",
    base_branch: "main",
    base_commit: "abc123",
    status: {
      path_exists: true,
      is_git_worktree: true,
      dirty: true,
      staged_count: 1,
      unstaged_count: 1,
      untracked_count: 0,
      branch: "refact/task/T-1",
      head_commit: "def456",
    },
    files: [
      {
        path: "src/lib.rs",
        status: "modified",
        source: "committed",
        additions: 2,
        deletions: 1,
      },
    ],
    stats: {
      committed_files: 1,
      staged_files: 0,
      unstaged_files: 1,
      untracked_files: 0,
      files_changed: 1,
    },
    patch: "diff --git a/src/lib.rs b/src/lib.rs\n+new line",
    patch_truncated: true,
  };
}

function makeWorktreeList(records: WorktreeRecordView[]): WorktreeListResponse {
  return {
    project_hash: "project-hash",
    source_workspace_root: "/repo",
    source_current_branch: "main",
    worktrees: records,
  };
}

function makeChatState(chatId: string, worktree?: WorktreeMeta | null): Chat {
  return {
    current_thread_id: chatId,
    open_thread_ids: [chatId],
    threads: {
      [chatId]: {
        thread: {
          id: chatId,
          messages: [],
          title: "",
          model: "",
          tool_use: "agent",
          mode: "agent",
          new_chat_suggested: { wasSuggested: false },
          boost_reasoning: false,
          include_project_info: true,
          auto_enrichment_enabled: true,
          worktree,
        },
        streaming: false,
        waiting_for_response: false,
        prevent_send: false,
        error: null,
        queued_items: [],
        send_immediately: false,
        attached_images: [],
        attached_text_files: [],
        background_agents: {},
        confirmation: {
          pause: false,
          pause_reasons: [],
          status: { wasInteracted: false, confirmationStatus: true },
        },
        snapshot_received: true,
        task_widget_expanded: false,
        memory_enrichment_user_touched: false,
        manual_preview_items: [],
        manual_preview_ran: false,
      },
    },
    system_prompt: {},
    tool_use: "agent",
    sse_refresh_requested: null,
    stream_version: 0,
  };
}

let records: WorktreeRecordView[];
let bus: ReturnType<typeof installWorktreeBus>;
let taskProjection:
  | { detail: TaskDetailProjection; board: TaskBoard }
  | undefined;

function syncStatus(id: string, targetBranch: string): WorktreeSyncResponse {
  return {
    id,
    status: "idle",
    source_head: "src-head",
    target_branch: targetBranch,
    target_head: "tgt-head",
    operation: null,
    conflicts: [],
    warnings: [],
    instructions: "",
  };
}

function mergeHandler(response: MergeWorktreeResponse, calls: JsonObject[]) {
  return http.post("*/v1/worktrees/:id/merge", async ({ request }) => {
    calls.push((await request.json()) as JsonObject);
    return HttpResponse.json(response);
  });
}

function taskHandlers(record: WorktreeRecordView) {
  const task: TaskMeta = {
    id: "task-1",
    name: "Task with worktree",
    status: "active",
    created_at: "2026-04-30T00:00:00Z",
    updated_at: "2026-04-30T00:00:00Z",
    cards_total: 1,
    cards_done: 0,
    cards_failed: 0,
    agents_active: 1,
    base_branch: "main",
  };
  const board: TaskBoard = {
    schema_version: 1,
    rev: 1,
    columns: [
      { id: "planned", title: "Planned" },
      { id: "doing", title: "Doing" },
      { id: "done", title: "Done" },
      { id: "failed", title: "Failed" },
    ],
    cards: [
      {
        id: "T-1",
        title: "Implement worktree",
        column: "doing",
        priority: "P1",
        depends_on: [],
        instructions: "Use a worktree.",
        assignee: "agent-1",
        agent_chat_id: "agent-T-1",
        status_updates: [],
        final_report: null,
        created_at: "2026-04-30T00:00:00Z",
        started_at: "2026-04-30T00:00:00Z",
        completed_at: null,
        agent_branch: record.meta.branch ?? undefined,
        agent_worktree: record.meta.id,
        agent_worktree_name: "agent-wt",
        target_files: [],
      },
    ],
  };
  taskProjection = {
    detail: {
      meta: task,
      board_summary: null,
      planner_trajectories: [],
      agent_trajectories: [],
    },
    board,
  };
  return [
    http.get("*/v1/task/task-1/memories", () =>
      HttpResponse.json({
        task_id: "task-1",
        since: "",
        new_count: 0,
        memories: [],
        warnings: [],
      }),
    ),
    http.get("*/v1/ping", () => HttpResponse.json({ status: "ok" })),
    http.get("*/v1/chat-modes", () =>
      HttpResponse.json({ modes: [], errors: [] }),
    ),
    http.get("*/v1/caps", () => HttpResponse.json({ chat_models: [] })),
    http.post("*/v1/buddy/diagnostics/collect", () => HttpResponse.json({})),
  ];
}

beforeEach(() => {
  records = [];
  taskProjection = undefined;
  bus = installWorktreeBus(({ topic, scope }) => {
    if (scope.resource_id === "task-1") {
      if (topic === "task.detail") return taskProjection?.detail;
      if (topic === "task.board") return taskProjection?.board;
    }
    const { kind, params } = variantParams(scope.variant);
    if (topic === "workspace.git" && kind === "diff") {
      const root = params.get("root");
      const path = params.get("paths");
      if (root && path === "src/lib.rs") {
        return {
          roots: [
            {
              root,
              patch: "",
              truncated: false,
              file_identities: {
                [path]: {
                  head: "head-content",
                  index: "index-content",
                  worktree: "worktree-content",
                },
              },
            },
          ],
        };
      }
    }
    if (topic !== "workspace.worktrees") return undefined;
    const id = params.get("id") ?? "";
    if (kind === "diff") return makeDiff(id);
    if (kind === "detail")
      return records.find((record) => record.meta.id === id);
    if (kind === "sync")
      return syncStatus(id, params.get("target_branch") ?? "main");
    if (kind === "" || kind === "list")
      return inventorySnapshot(makeWorktreeList(records));
    return undefined;
  });
  server.use(http.get("*/v1/tools", () => HttpResponse.json([])));
});

describe("Worktree lifecycle GUI", () => {
  test("legacy diff panel opens an ephemeral review tab without changing chat scope", async () => {
    const record = makeRecord();
    const store = setUpStore({
      config: configState(),
      chat: makeChatState("chat-1", record.meta),
    });
    const onOpenChange = vi.fn();
    render(
      <WorktreeDiffPanel open record={record} onOpenChange={onOpenChange} />,
      { store },
    );
    await waitFor(() => expect(onOpenChange).toHaveBeenCalledWith(false));
    const serialized = JSON.stringify(store.getState().workspace);
    expect(serialized).toContain("worktreediff:");
    expect(store.getState().chat).toEqual(
      expect.objectContaining({ current_thread_id: "chat-1" }),
    );
  });

  test("diff surface queries an id, shows layers and truncation independently of the viewer", async () => {
    server.use(
      http.get("*/v1/git/file", () =>
        HttpResponse.json({
          content: "",
          exists: true,
          binary: false,
          truncated: false,
          size_bytes: 0,
        }),
      ),
    );
    render(
      <WorktreeDiffSurface
        descriptor={{
          worktreeId: "wt-id-only",
          sourceWorkspaceRoot: "/repo",
          root: "/tmp/refact/wt-id-only",
        }}
      />,
      { preloadedState: { config: configState() } },
    );
    expect(
      await screen.findByRole("navigation", {
        name: "All changed files and layers",
      }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: /src\/lib.rs committed/ }),
    ).toBeInTheDocument();
    expect(screen.getByText(/Summary patch truncated/)).toBeInTheDocument();
    const diffQueries = bus.controls
      .flatMap((request) => request.replace ?? [])
      .flatMap(({ topic, scope }) => {
        if (topic !== "workspace.worktrees" || scope.kind !== "project")
          return [];
        const { kind, params } = variantParams(scope.variant);
        return kind === "diff"
          ? [
              {
                id: params.get("id"),
                root: params.get("source_workspace_root"),
              },
            ]
          : [];
      });
    expect(diffQueries).not.toHaveLength(0);
    expect(
      diffQueries.every(
        ({ id, root }) => id === "wt-id-only" && root === "/repo",
      ),
    ).toBe(true);
  });

  test("merge modal reports completion and keeps cleanup warnings visible", async () => {
    const record = makeRecord();
    const mergeCalls: JsonObject[] = [];
    const onOpenChange = vi.fn();
    server.use(
      mergeHandler(
        {
          id: record.meta.id,
          status: "merged",
          merged: true,
          strategy: "squash",
          source_branch: record.meta.branch ?? "refact/task/T-1",
          target_branch: "main",
          cleanup: {
            worktree_deleted: true,
            branch_deleted: false,
            registry_deleted: true,
            stale_path: false,
            warnings: ["branch deletion failed"],
          },
          conflict: null,
          affected_references: [],
          affected_reference_count: 1,
          warnings: [],
        },
        mergeCalls,
      ),
    );
    const store = setUpStore({ config: configState() });
    const onMerged = vi.fn();

    const { user } = render(
      <MergeWorktreeModal
        open
        worktreeId={record.meta.id}
        record={record}
        taskId="task-1"
        onOpenChange={onOpenChange}
        onMerged={onMerged}
      />,
      { store },
    );

    expect(
      screen.getByRole("checkbox", {
        name: "Include uncommitted changes by auto-committing first",
      }),
    ).toBeChecked();
    await user.click(screen.getByRole("button", { name: "Merge" }));

    expect(await screen.findByText("Merge completed.")).toBeInTheDocument();
    expect(
      await screen.findByText("branch deletion failed"),
    ).toBeInTheDocument();
    expect(mergeCalls[0]).toMatchObject({
      strategy: "squash",
      target_branch: "main",
      delete_after_merge: true,
      include_uncommitted: true,
    });
    expect(onMerged).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ id: record.meta.id, status: "merged" }),
    );
    expect(onOpenChange).not.toHaveBeenCalledWith(false);
  });

  test("dirty-target preservation needs explicit consent and keeps refusal evidence after a failed retry", async () => {
    const calls: JsonObject[] = [];
    const onMerged = vi.fn();
    const onOpenChange = vi.fn();
    const warning =
      "Target changes were not merged; retry with acknowledge_dirty_baseline=true to stash and restore them.";
    server.use(
      http.post("*/v1/worktrees/:id/merge", async ({ request }) => {
        calls.push((await request.json()) as JsonObject);
        if (calls.length === 1)
          return HttpResponse.json({
            status: "dirty_baseline",
            merged: false,
            warnings: [warning],
          });
        return HttpResponse.json(
          { error: "Target restoration needs attention" },
          { status: 409 },
        );
      }),
    );
    const { user } = render(
      <MergeWorktreeModal
        open
        record={makeRecord()}
        onOpenChange={onOpenChange}
        onMerged={onMerged}
      />,
      { preloadedState: { config: configState() } },
    );
    const consent = screen.getByRole("checkbox", {
      name: "Allow stashing and restoring uncommitted target changes",
    });
    expect(consent).not.toBeChecked();
    await user.click(screen.getByRole("button", { name: "Merge" }));
    expect(await screen.findByText(warning)).toBeVisible();
    expect(calls).toHaveLength(1);
    expect(calls[0]).toMatchObject({ acknowledge_dirty_baseline: false });
    await user.click(consent);
    expect(calls).toHaveLength(1);
    await user.click(screen.getByRole("button", { name: "Merge" }));
    expect(
      await screen.findByText("Target restoration needs attention"),
    ).toBeVisible();
    expect(calls).toHaveLength(2);
    expect(calls[1]).toMatchObject({ acknowledge_dirty_baseline: true });
    expect(screen.getByText(warning)).toBeVisible();
    expect(screen.queryByText("Merge completed.")).not.toBeInTheDocument();
    expect(onMerged).not.toHaveBeenCalled();
    expect(onOpenChange).not.toHaveBeenCalled();
  });

  test("target preservation consent resets on target, worktree and modal changes", async () => {
    const calls: JsonObject[] = [];
    server.use(
      mergeHandler({ status: "dirty_baseline", merged: false }, calls),
    );
    const element = (record: WorktreeRecordView, open = true) => (
      <MergeWorktreeModal
        open={open}
        record={record}
        onOpenChange={() => undefined}
      />
    );
    const first = makeRecord();
    const second = makeRecord("wt-2", "refact/task/T-2");
    const { user, rerender } = render(element(first), {
      preloadedState: { config: configState() },
    });
    const consent = () =>
      screen.getByRole("checkbox", {
        name: "Allow stashing and restoring uncommitted target changes",
      });
    await user.click(consent());
    await user.type(screen.getByLabelText("Target branch"), "-release");
    expect(consent()).not.toBeChecked();
    await user.click(consent());
    rerender(element({ ...first, updated_at: "new timestamp" }));
    expect(consent()).toBeChecked();
    rerender(element(second));
    expect(consent()).not.toBeChecked();
    await user.click(screen.getByRole("button", { name: "Merge" }));
    await waitFor(() => expect(calls).toHaveLength(1));
    expect(calls[0]).toMatchObject({ acknowledge_dirty_baseline: false });
    await user.click(consent());
    rerender(element(second, false));
    rerender(element(second));
    expect(consent()).not.toBeChecked();
  });

  test.each(["worktree round trip", "close and reopen"])(
    "does not publish a delayed merge after %s",
    async (transition) => {
      let release: () => void = () => undefined;
      const gate = new Promise<void>((resolve) => {
        release = resolve;
      });
      let started = false;
      const onMerged = vi.fn();
      const onOpenChange = vi.fn();
      server.use(
        http.post("*/v1/worktrees/:id/merge", async () => {
          started = true;
          await gate;
          return HttpResponse.json({ merged: true, status: "merged" });
        }),
      );
      const element = (id = "wt-1", open = true) => (
        <MergeWorktreeModal
          open={open}
          worktreeId={id}
          record={makeRecord(id)}
          onOpenChange={onOpenChange}
          onMerged={onMerged}
        />
      );
      const { user, rerender } = render(element(), {
        preloadedState: { config: configState() },
      });
      await user.click(screen.getByRole("button", { name: "Merge" }));
      await waitFor(() => expect(started).toBe(true));
      rerender(
        transition === "worktree round trip"
          ? element("wt-2")
          : element("wt-1", false),
      );
      rerender(element());
      release();
      await waitFor(() =>
        expect(screen.getByRole("button", { name: "Merge" })).toBeEnabled(),
      );
      expect(onMerged).not.toHaveBeenCalled();
      expect(onOpenChange).not.toHaveBeenCalled();
      expect(screen.queryByText("Merge completed.")).not.toBeInTheDocument();
    },
  );

  test("merge modal displays structured backend error text", async () => {
    const record = makeRecord();
    server.use(
      http.post("*/v1/worktrees/:id/merge", () =>
        HttpResponse.json(
          {
            code: "conflict",
            error:
              "Worktree has uncommitted changes; include them or commit first.",
          },
          { status: 409 },
        ),
      ),
    );

    const { user } = render(
      <MergeWorktreeModal
        open
        worktreeId={record.meta.id}
        record={record}
        onOpenChange={() => undefined}
      />,
      { preloadedState: { config: configState() } },
    );

    await user.click(screen.getByRole("button", { name: "Merge" }));

    expect(
      await screen.findByText(
        "Worktree has uncommitted changes; include them or commit first.",
      ),
    ).toBeInTheDocument();
  });

  test("merge modal closes after success without deleting the worktree", async () => {
    const record = makeRecord();
    const onMerged = vi.fn();
    function MergeDialog() {
      const [open, setOpen] = useState(true);
      return (
        <MergeWorktreeModal
          open={open}
          record={record}
          onOpenChange={setOpen}
          onMerged={onMerged}
        />
      );
    }
    server.use(mergeHandler({ status: "merged", merged: true }, []));

    const { user } = render(<MergeDialog />, {
      preloadedState: { config: configState() },
    });
    await user.click(screen.getByRole("button", { name: "Merge" }));

    await waitFor(() => {
      expect(onMerged).toHaveBeenCalledOnce();
      expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    });
  });

  test("merge modal preserves edits and conflicts across background record refreshes", async () => {
    const record = makeRecord();
    const onOpenChange = vi.fn();
    const conflict: MergeWorktreeResponse = {
      status: "conflict",
      merged: false,
      conflict: {
        files: ["src/conflict.ts"],
        aborted: true,
        merge_in_progress: false,
        instructions: "Resolve conflict markers.",
      },
    };
    server.use(mergeHandler(conflict, []));
    const dialog = (currentRecord?: WorktreeRecordView) => (
      <MergeWorktreeModal
        open
        worktreeId={record.meta.id}
        record={currentRecord}
        onOpenChange={onOpenChange}
      />
    );
    const { user, rerender } = render(dialog(record), {
      preloadedState: { config: configState() },
    });
    const target = screen.getByLabelText("Target branch");
    await user.clear(target);
    await user.type(target, "release");
    await user.click(
      screen.getByRole("checkbox", {
        name: "Delete worktree after merge or if there is nothing to merge",
      }),
    );

    rerender(dialog({ ...record, updated_at: "2026-04-30T00:00:05Z" }));
    expect(target).toHaveValue("release");
    expect(
      screen.getByRole("checkbox", {
        name: "Delete worktree after merge or if there is nothing to merge",
      }),
    ).not.toBeChecked();

    await user.click(screen.getByRole("button", { name: "Merge" }));
    expect(await screen.findByText("src/conflict.ts")).toBeInTheDocument();
    rerender(dialog({ ...record, updated_at: "2026-04-30T00:00:10Z" }));
    expect(screen.getByText("src/conflict.ts")).toBeInTheDocument();
    rerender(dialog(undefined));
    expect(screen.getByText("src/conflict.ts")).toBeInTheDocument();
    expect(onOpenChange).not.toHaveBeenCalledWith(false);
  });

  test("merge modal allows opting out of uncommitted changes", async () => {
    const record = makeRecord();
    const mergeCalls: JsonObject[] = [];
    server.use(
      mergeHandler(
        {
          id: record.meta.id,
          status: "merged",
          merged: true,
          strategy: "squash",
          source_branch: record.meta.branch ?? "refact/task/T-1",
          target_branch: "main",
          cleanup: null,
          conflict: null,
          affected_references: [],
          affected_reference_count: 1,
          warnings: [],
        },
        mergeCalls,
      ),
    );

    const { user } = render(
      <MergeWorktreeModal
        open
        worktreeId={record.meta.id}
        record={record}
        onOpenChange={() => undefined}
      />,
      { preloadedState: { config: configState() } },
    );

    await user.click(
      screen.getByRole("checkbox", {
        name: "Include uncommitted changes by auto-committing first",
      }),
    );
    await user.click(screen.getByRole("button", { name: "Merge" }));

    expect(await screen.findByText("Merge completed.")).toBeInTheDocument();
    expect(mergeCalls[0]).toMatchObject({ include_uncommitted: false });
  });

  test("merge modal reports no-op cleanup and invokes completion callback", async () => {
    const record = makeRecord();
    const onMerged = vi.fn();
    const onOpenChange = vi.fn();
    server.use(
      mergeHandler(
        {
          id: record.meta.id,
          status: "nothing_to_merge",
          merged: false,
          strategy: "squash",
          source_branch: record.meta.branch ?? "refact/task/T-1",
          target_branch: "main",
          cleanup: {
            worktree_deleted: true,
            branch_deleted: true,
            registry_deleted: true,
            stale_path: false,
            warnings: [],
          },
          conflict: null,
          affected_references: [],
          affected_reference_count: 1,
          warnings: [],
        },
        [],
      ),
    );

    const { user } = render(
      <MergeWorktreeModal
        open
        worktreeId={record.meta.id}
        record={record}
        onOpenChange={onOpenChange}
        onMerged={onMerged}
      />,
      { preloadedState: { config: configState() } },
    );

    expect(
      screen.getByRole("checkbox", {
        name: "Delete worktree after merge or if there is nothing to merge",
      }),
    ).toBeChecked();

    await user.click(screen.getByRole("button", { name: "Merge" }));

    expect(await screen.findByText("Nothing to merge.")).toBeInTheDocument();
    expect(onMerged).toHaveBeenCalledWith(
      expect.objectContaining({ status: "nothing_to_merge" }),
    );
    expect(onOpenChange).toHaveBeenCalledWith(false);
  });

  test("merge modal closes a clean no-op when cleanup was not requested", async () => {
    const record = makeRecord();
    const onOpenChange = vi.fn();
    const onMerged = vi.fn();
    server.use(mergeHandler({ status: "nothing_to_merge", merged: false }, []));
    const { user } = render(
      <MergeWorktreeModal
        open
        record={record}
        onOpenChange={onOpenChange}
        onMerged={onMerged}
      />,
      { preloadedState: { config: configState() } },
    );

    await user.click(
      screen.getByRole("checkbox", {
        name: "Delete worktree after merge or if there is nothing to merge",
      }),
    );
    await user.click(screen.getByRole("button", { name: "Merge" }));

    await waitFor(() => expect(onOpenChange).toHaveBeenCalledWith(false));
    expect(onMerged).toHaveBeenCalledWith(
      expect.objectContaining({ status: "nothing_to_merge" }),
    );
  });

  test("merge modal completes a clean no-op when cleanup metadata is absent", async () => {
    const onOpenChange = vi.fn();
    const onMerged = vi.fn();
    server.use(mergeHandler({ status: "nothing_to_merge", merged: false }, []));
    const { user } = render(
      <MergeWorktreeModal
        open
        record={makeRecord()}
        onOpenChange={onOpenChange}
        onMerged={onMerged}
      />,
      { preloadedState: { config: configState() } },
    );

    await user.click(screen.getByRole("button", { name: "Merge" }));

    await waitFor(() => expect(onOpenChange).toHaveBeenCalledWith(false));
    expect(onMerged).toHaveBeenCalledWith(
      expect.objectContaining({ status: "nothing_to_merge" }),
    );
  });

  test("merge modal does not report no-op cleanup completion when nothing was deleted", async () => {
    const record = makeRecord();
    const onMerged = vi.fn();
    const onOpenChange = vi.fn();
    server.use(
      mergeHandler(
        {
          id: record.meta.id,
          status: "nothing_to_merge",
          merged: false,
          strategy: "squash",
          source_branch: record.meta.branch ?? "refact/task/T-1",
          target_branch: "main",
          cleanup: {
            worktree_deleted: false,
            branch_deleted: false,
            registry_deleted: false,
            stale_path: false,
            warnings: ["cleanup failed"],
          },
          conflict: null,
          affected_references: [],
          affected_reference_count: 1,
          warnings: [],
        },
        [],
      ),
    );

    const { user } = render(
      <MergeWorktreeModal
        open
        worktreeId={record.meta.id}
        record={record}
        onOpenChange={onOpenChange}
        onMerged={onMerged}
      />,
      { preloadedState: { config: configState() } },
    );

    await user.click(screen.getByRole("button", { name: "Merge" }));

    expect(await screen.findByText("Nothing to merge.")).toBeInTheDocument();
    expect(onMerged).not.toHaveBeenCalled();
    expect(onOpenChange).not.toHaveBeenCalledWith(false);
  });

  test("merge modal clears stale result when a retry fails", async () => {
    const record = makeRecord();
    let callCount = 0;
    server.use(
      http.post("*/v1/worktrees/:id/merge", () => {
        callCount += 1;
        if (callCount === 1) {
          return HttpResponse.json({
            id: record.meta.id,
            status: "merged",
            merged: true,
            strategy: "squash",
            source_branch: record.meta.branch ?? "refact/task/T-1",
            target_branch: "main",
            cleanup: null,
            conflict: null,
            affected_references: [],
            affected_reference_count: 1,
            warnings: [],
          });
        }
        return HttpResponse.json(
          {
            code: "conflict",
            error: "Target workspace has uncommitted changes.",
          },
          { status: 409 },
        );
      }),
    );

    const { user } = render(
      <MergeWorktreeModal
        open
        worktreeId={record.meta.id}
        record={record}
        onOpenChange={() => undefined}
      />,
      { preloadedState: { config: configState() } },
    );

    await user.click(screen.getByRole("button", { name: "Merge" }));
    expect(await screen.findByText("Merge completed.")).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Merge" }));

    expect(
      await screen.findByText("Target workspace has uncommitted changes."),
    ).toBeInTheDocument();
    expect(screen.queryByText("Merge completed.")).not.toBeInTheDocument();
  });

  test("merge conflict path lists files and exposes Ask Refact action", async () => {
    const dirtyRecord = makeRecord();
    const record = {
      ...dirtyRecord,
      status: { ...dirtyRecord.status, dirty: false },
    };
    const askRefact = vi.fn();
    const syncActions: string[] = [];
    server.use(
      http.post("*/v1/worktrees/:id/sync", async ({ request }) => {
        const body = (await request.json()) as { action: string };
        syncActions.push(body.action);
        return HttpResponse.json(
          { error: "Unexpected synchronization mutation" },
          { status: 409 },
        );
      }),
      mergeHandler(
        {
          id: record.meta.id,
          status: "conflict",
          merged: false,
          strategy: "merge",
          source_branch: record.meta.branch ?? "refact/task/T-1",
          target_branch: "main",
          conflict: {
            files: ["src/conflict.ts"],
            aborted: true,
            merge_in_progress: false,
            instructions: "Resolve conflict markers.",
          },
          affected_references: [],
          affected_reference_count: 1,
          warnings: [],
        },
        [],
      ),
    );

    const { user } = render(
      <MergeWorktreeModal
        open
        worktreeId={record.meta.id}
        record={record}
        onOpenChange={() => undefined}
        onAskRefact={askRefact}
      />,
      { preloadedState: { config: configState() } },
    );

    await user.click(screen.getByRole("button", { name: "Merge" }));

    expect(
      await screen.findByText("Merge conflicts detected."),
    ).toBeInTheDocument();
    expect(screen.getAllByText("src/conflict.ts").length).toBeGreaterThan(0);
    await user.click(
      screen.getByRole("button", { name: "Ask Refact to resolve conflicts" }),
    );
    await waitFor(() => expect(askRefact).toHaveBeenCalledOnce());
    expect(syncActions).toEqual([]);
    const [files, response, handoff] = askRefact.mock.calls[0] as unknown as [
      string[],
      MergeWorktreeResponse,
      {
        sync: { operation?: { operation_id: string } };
      },
    ];
    expect(files).toEqual(["src/conflict.ts"]);
    expect(response.status).toBe("conflict");
    expect(handoff.sync.operation).toBeNull();
  });

  test("menu review row opens diff and merge flows", async () => {
    const record = makeRecord("wt-menu", "refact/task/menu");
    const mergeCalls: JsonObject[] = [];
    server.use(
      mergeHandler(
        {
          id: record.meta.id,
          status: "merged",
          merged: true,
          strategy: "squash",
          source_branch: record.meta.branch ?? "refact/task/menu",
          target_branch: "main",
          cleanup: null,
          conflict: null,
          affected_references: [],
          affected_reference_count: 1,
          warnings: [],
        },
        mergeCalls,
      ),
    );

    const { user } = render(
      <Popover.Root open>
        <WorktreeMenu
          chatId="chat-1"
          currentWorktree={record.meta}
          currentRecord={record}
          records={[record]}
          isLoading={false}
          canCopyPath
          onCreate={() => undefined}
          onSelect={() => undefined}
          onDetach={() => undefined}
          onOpenInNewWindow={() => undefined}
          onCopyPath={() => undefined}
        />
      </Popover.Root>,
      {
        preloadedState: {
          config: configState(),
          chat: makeChatState("chat-1", record.meta),
        },
      },
    );

    const diffButton = screen.getByRole("button", {
      name: "View worktree diff",
    });
    expect(diffButton).not.toHaveTextContent("Diff");
    await user.click(diffButton);
    expect(
      screen.queryByRole("dialog", { name: "Worktree diff" }),
    ).not.toBeInTheDocument();

    const mergeButton = screen.getByRole("button", { name: "Merge worktree" });
    expect(mergeButton).not.toHaveTextContent("Merge");
    await user.click(mergeButton);
    await user.click(await screen.findByRole("button", { name: "Merge" }));

    await waitFor(() => {
      expect(mergeCalls).toHaveLength(1);
      expect(
        screen.queryByRole("dialog", { name: "Merge worktree" }),
      ).not.toBeInTheDocument();
    });
    expect(screen.getByText("Worktree merged.")).toBeInTheDocument();
    expect(mergeCalls[0]).toMatchObject({
      strategy: "squash",
      target_branch: "main",
      delete_after_merge: true,
      include_uncommitted: true,
    });

    server.use(mergeHandler({ status: "nothing_to_merge", merged: false }, []));
    await user.click(screen.getByRole("button", { name: "Merge worktree" }));
    await user.click(await screen.findByRole("button", { name: "Merge" }));
    await waitFor(() => {
      expect(
        screen.queryByRole("dialog", { name: "Merge worktree" }),
      ).not.toBeInTheDocument();
    });
    expect(screen.getByText("Nothing to merge.")).toBeInTheDocument();
  });

  test("delete confirmation calls endpoint and shows shared-use warning", async () => {
    const record = makeRecord("wt-shared", "refact/task/shared", 2);
    const deleteCalls: string[] = [];
    const onDetach = vi.fn();
    server.use(
      http.delete("*/v1/worktrees/:id", ({ params }) => {
        deleteCalls.push(String(params.id));
        return HttpResponse.json({
          deleted: true,
          branch_deleted: false,
          stale_path: false,
          affected_references: record.references,
          affected_reference_count: 2,
          warnings: [],
        });
      }),
    );

    const { user } = render(
      <Popover.Root open>
        <WorktreeMenu
          chatId="chat-1"
          currentWorktree={record.meta}
          currentRecord={record}
          records={[record]}
          isLoading={false}
          canCopyPath
          onCreate={() => undefined}
          onSelect={() => undefined}
          onDetach={onDetach}
          onOpenInNewWindow={() => undefined}
          onCopyPath={() => undefined}
        />
      </Popover.Root>,
      {
        preloadedState: {
          config: configState(),
          chat: makeChatState("chat-1", record.meta),
        },
      },
    );

    await user.click(
      screen.getByRole("button", { name: "Delete or discard worktree" }),
    );

    expect(
      await screen.findByRole("heading", { name: "Delete worktree" }),
    ).toBeInTheDocument();
    const sharedWarning = screen.getByText(
      /This worktree is shared by 2 references/,
    );
    expect(
      fireEvent.pointerDown(sharedWarning, { button: 0, cancelable: true }),
    ).toBe(true);
    await user.click(sharedWarning);
    expect(
      screen.getByRole("dialog", { name: "Delete worktree" }),
    ).toBeInTheDocument();
    expect(deleteCalls).toHaveLength(0);
    expect(
      screen.getByRole("checkbox", { name: "Delete git branch too" }),
    ).not.toBeChecked();
    await user.click(screen.getByRole("button", { name: "Delete worktree" }));

    await waitFor(() => expect(deleteCalls).toEqual(["wt-shared"]));
    expect(onDetach).toHaveBeenCalled();
  });

  test("task workspace shows worktree badge and card detail actions", async () => {
    const record = makeRecord("wt-task", "refact/task/T-1");
    records = [record];
    server.use(...taskHandlers(record));

    const { user } = render(<TaskWorkspace taskId="task-1" />, {
      preloadedState: { config: configState() },
    });

    const worktreeTitles = await screen.findAllByText("Implement worktree");
    expect(worktreeTitles.length).toBeGreaterThan(0);
    expect(screen.getByText("agent-wt")).toBeInTheDocument();

    const kanbanTitle = worktreeTitles.find((title) =>
      title.closest("[class*='kanbanCard']"),
    );
    if (!kanbanTitle) {
      throw new Error("Kanban card title not found");
    }
    await user.click(kanbanTitle);

    expect(await screen.findByText("Worktree")).toBeInTheDocument();
    expect(
      screen.getAllByRole("button", { name: "View Diff" }),
    ).not.toHaveLength(0);
    expect(screen.getAllByRole("button", { name: "Merge" })).not.toHaveLength(
      0,
    );
    expect(screen.getByRole("button", { name: "Open" })).toBeInTheDocument();
    expect(
      screen.getAllByRole("button", { name: "Discard/Delete" }),
    ).not.toHaveLength(0);
  });
});
