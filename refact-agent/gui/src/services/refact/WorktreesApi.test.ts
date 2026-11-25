import { createElement } from "react";
import { configureStore } from "@reduxjs/toolkit";
import { describe, expect, test } from "vitest";
import { http, HttpResponse } from "msw";
import { server } from "../../utils/mockServer";
import { screen } from "../../utils/test-utils";
import {
  installWorktreeBus,
  inventorySnapshot,
  renderOnWorktreeBus,
} from "../../features/Worktrees/worktreeBusTestFixture";
import { encodeVariant } from "./eventBus/variant";
import type { EngineApiConfig } from "./apiUrl";
import {
  useGetWorktreeDiffQuery,
  useGetWorktreeQuery,
  useListWorktreesQuery,
  worktreesApi,
  type WorktreeDiffResponse,
  type WorktreeRecordView,
} from "./worktrees";

type TestConfigState = EngineApiConfig & {
  apiKey: string | null;
};

function createTestStore(config: TestConfigState) {
  return configureStore({
    reducer: {
      config: (state: TestConfigState = config) => state,
      [worktreesApi.reducerPath]: worktreesApi.reducer,
    },
    middleware: (getDefaultMiddleware) =>
      getDefaultMiddleware().concat(worktreesApi.middleware),
  });
}

function makeWorktreeRecord(id = "wt-1"): WorktreeRecordView {
  return {
    meta: {
      id,
      kind: "chat",
      root: `/tmp/${id}`,
      source_workspace_root: "/repo",
      repo_root: "/repo",
      branch: `refact/${id}`,
      base_branch: "main",
      base_commit: "abc123",
      enforce: false,
    },
    created_at: "2026-04-30T00:00:00Z",
    updated_at: "2026-04-30T00:00:00Z",
    references: [{ kind: "chat", chat_id: "chat-1" }],
    reference_count: 1,
    status: {
      path_exists: true,
      is_git_worktree: true,
      dirty: false,
      staged_count: 0,
      unstaged_count: 0,
      untracked_count: 0,
      branch: `refact/${id}`,
      head_commit: "abc123",
    },
  };
}

function makeDiffResponse(id = "wt-1"): WorktreeDiffResponse {
  return {
    id,
    status: {
      path_exists: true,
      is_git_worktree: true,
      dirty: false,
      staged_count: 0,
      unstaged_count: 0,
      untracked_count: 0,
    },
    files: [],
    stats: {
      committed_files: 0,
      staged_files: 0,
      unstaged_files: 0,
      untracked_files: 0,
      files_changed: 0,
    },
    patch: "",
    patch_truncated: false,
  };
}

function captureWorktreePost(path: string, response: Record<string, unknown>) {
  const requests: Request[] = [];
  server.use(
    http.post(`*/v1/worktrees${path}`, ({ request }) => {
      requests.push(request);
      return HttpResponse.json(response);
    }),
  );
  return requests;
}

describe("Worktrees RTK Query API", () => {
  test("createWorktree uses local IDE fallback auth and request body", async () => {
    const requests = captureWorktreePost("", {
      worktree: makeWorktreeRecord(),
      branch_was_created: true,
      dirty_source_warning: false,
      warnings: [],
    });
    const store = createTestStore({
      host: "ide",
      lspPort: 8123,
      apiKey: "test-token",
    });

    const request = store.dispatch(
      worktreesApi.endpoints.createWorktree.initiate({
        source_workspace_root: "/repo",
        branch: "feature/worktree",
        chat_id: "chat-1",
        kind: "chat",
      }),
    );
    await request.unwrap();

    expect(requests).toHaveLength(1);
    const [fetchRequest] = requests;
    expect(fetchRequest.url).toBe("http://127.0.0.1:8123/v1/worktrees");
    expect(fetchRequest.method).toBe("POST");
    expect(fetchRequest.headers.get("authorization")).toBe("Bearer test-token");
    await expect(fetchRequest.clone().json()).resolves.toEqual({
      source_workspace_root: "/repo",
      branch: "feature/worktree",
      chat_id: "chat-1",
      kind: "chat",
    });
  });

  test("worktree reads use the relative event bus and exact scoped variants", async () => {
    const root = "/repo with spaces";
    const id = "wt-1";
    const listVariant = encodeVariant("list", {
      source_workspace_root: root,
      include_branches: false,
    });
    const detailVariant = encodeVariant("detail", {
      id,
      source_workspace_root: root,
    });
    const diffVariant = encodeVariant("diff", {
      id,
      source_workspace_root: root,
      max_patch_bytes: 4096,
    });
    const detail = makeWorktreeRecord(id);
    detail.meta.source_workspace_root = root;
    const diff = { ...makeDiffResponse(id), patch: "+first patch" };
    const bus = installWorktreeBus(({ topic, scope }) => {
      if (topic !== "workspace.worktrees") return undefined;
      if (scope.variant === listVariant) {
        return inventorySnapshot({
          project_hash: "abc",
          source_workspace_root: root,
          source_current_branch: "current branch",
          source_branches: [],
          worktrees: [detail],
        });
      }
      if (scope.variant === detailVariant) return detail;
      if (scope.variant === diffVariant) return diff;
      return undefined;
    });

    function Projections() {
      const list = useListWorktreesQuery({
        source_workspace_root: root,
        include_branches: false,
      });
      const record = useGetWorktreeQuery({ id, source_workspace_root: root });
      const patch = useGetWorktreeDiffQuery({
        id,
        source_workspace_root: root,
        max_patch_bytes: 4096,
      });
      return createElement(
        "div",
        null,
        createElement("p", null, list.data?.source_current_branch),
        createElement("p", null, record.data?.meta.branch),
        createElement("pre", null, patch.data?.patch),
      );
    }
    renderOnWorktreeBus(createElement(Projections), {
      preloadedState: {
        config: {
          host: "web",
          dev: true,
          lspPort: 8123,
          lspUrl: "http://127.0.0.1:8123",
          themeProps: {},
        },
      },
    });

    expect(await screen.findByText("current branch")).toBeVisible();
    expect(await screen.findByText("refact/wt-1")).toBeVisible();
    expect(await screen.findByText("+first patch")).toBeVisible();
    expect(bus.requests).toHaveLength(1);
    expect(bus.requests[0].url).toBe(
      new URL("/v1/event-bus", window.location.href).href,
    );
    bus.push("workspace.worktrees", diffVariant, {
      ...diff,
      patch: "+updated patch",
    });
    expect(await screen.findByText("+updated patch")).toBeVisible();
    expect(screen.queryByText("+first patch")).not.toBeInTheDocument();
  });

  test("mergeWorktree uses remote configured origin and preserves body", async () => {
    const requests = captureWorktreePost("/wt-remote/merge", {
      id: "wt-remote",
      status: "merged",
      merged: true,
    });
    const store = createTestStore({
      host: "web",
      lspPort: 8123,
      lspUrl: "https://remote.example.com:9443/proxy/v1/ping?stale=true",
      apiKey: null,
    });

    const request = store.dispatch(
      worktreesApi.endpoints.mergeWorktree.initiate({
        id: "wt-remote",
        source_workspace_root: "/repo",
        strategy: "squash",
        target_branch: "main",
        delete_after_merge: true,
        include_uncommitted: false,
        commit_message: "merge worktree",
        generate_commit_message: false,
      }),
    );
    await request.unwrap();

    expect(requests).toHaveLength(1);
    const [fetchRequest] = requests;
    const url = new URL(fetchRequest.url);
    expect(fetchRequest.url).toBe(
      "https://remote.example.com:9443/proxy/v1/worktrees/wt-remote/merge?source_workspace_root=%2Frepo",
    );
    expect(url.origin).toBe("https://remote.example.com:9443");
    expect(url.pathname).toBe("/proxy/v1/worktrees/wt-remote/merge");
    expect(fetchRequest.method).toBe("POST");
    await expect(fetchRequest.clone().json()).resolves.toEqual({
      strategy: "squash",
      target_branch: "main",
      delete_after_merge: true,
      include_uncommitted: false,
      commit_message: "merge worktree",
      generate_commit_message: false,
    });
  });

  test("mergeWorktree uses relative URL in engine-served web mode", async () => {
    const requests = captureWorktreePost("/wt-1/merge", {
      id: "wt-1",
      merged: true,
    });
    const store = createTestStore({
      host: "web",
      engineServed: true,
      lspPort: 8123,
      lspUrl: "http://127.0.0.1:8123",
      apiKey: null,
    });

    const request = store.dispatch(
      worktreesApi.endpoints.mergeWorktree.initiate({
        id: "wt-1",
        source_workspace_root: "/repo",
        strategy: "merge",
      }),
    );
    await request.unwrap();

    expect(requests).toHaveLength(1);
    const url = new URL(requests[0].url);
    expect(url.origin).toBe(window.location.origin);
    expect(url.pathname).toBe("/v1/worktrees/wt-1/merge");
    expect(url.searchParams.get("source_workspace_root")).toBe("/repo");
  });

  test("openWorktree sanitizes stale lspUrl before building URL", async () => {
    const requests = captureWorktreePost("/wt-1/open", {
      id: "wt-1",
      path: "/repo-wt",
      can_open_folder: true,
    });
    const store = createTestStore({
      host: "web",
      lspPort: 8123,
      lspUrl:
        "https://remote.example.com/root/v1/worktrees/stale/open?old=true",
      apiKey: null,
    });

    const request = store.dispatch(
      worktreesApi.endpoints.openWorktree.initiate({
        id: "wt-1",
        source_workspace_root: "/repo",
      }),
    );
    await request.unwrap();

    expect(requests).toHaveLength(1);
    const [fetchRequest] = requests;
    expect(fetchRequest.url).toBe(
      "https://remote.example.com/root/v1/worktrees/wt-1/open?source_workspace_root=%2Frepo",
    );
    expect(fetchRequest.method).toBe("POST");
  });
});
