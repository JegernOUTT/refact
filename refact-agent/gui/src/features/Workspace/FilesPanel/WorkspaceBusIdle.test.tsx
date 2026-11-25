import { http, HttpResponse } from "msw";
import { expect, it, vi } from "vitest";
import { act } from "react-dom/test-utils";
import { fireEvent, screen, waitFor } from "../../../utils/test-utils";
import { server } from "../../../utils/mockServer";
import {
  installWorktreeBus,
  inventorySnapshot,
  renderOnWorktreeBus,
} from "../../Worktrees/worktreeBusTestFixture";
import { WorktreeControl } from "../../Worktrees/WorktreeControl";
import { setThreadWorktree } from "../../Chat/Thread";
import { selectBusProjection } from "../../../services/refact/eventBus/store";
import type {
  PrivacyPolicyResponse,
  ResolvedPrivacyZone,
} from "../../../services/refact/privacy";
import type { WorktreeRecordView } from "../../../services/refact/worktrees";
import { GitDock } from "../GitPanel/GitDock";
import { useGitDiffSides } from "../GitPanel/diff/useGitDiffSides";
import { FilesPanel } from "./FilesPanel";
import { variantParams } from "./workspaceBusFixture";

const root = "/repo";
const path = "notes.md";
const privacyZone: ResolvedPrivacyZone = {
  name: "normal",
  send_to: ["workspace-provider"],
  on_shell_read: "withhold",
};
const privacyPolicy: PrivacyPolicyResponse = {
  policy: {
    blocked: [],
    zones: [{ ...privacyZone, patterns: ["**"] }],
    subagents: { report_declassifies: true },
    tool_access: { providers: {} },
  },
  destinations: [
    {
      id: "workspace-provider",
      kind: "provider",
      display_name: "Workspace provider",
    },
  ],
  match_counts: { normal: 1 },
  error: null,
  source_paths: [],
  has_project_overrides: false,
};
const record: WorktreeRecordView = {
  meta: {
    id: "wt-1",
    kind: "chat",
    root,
    source_workspace_root: root,
    repo_root: root,
    branch: "scratch",
    enforce: true,
  },
  created_at: "",
  updated_at: "",
  references: [],
  reference_count: 0,
  status: {
    path_exists: true,
    is_git_worktree: true,
    dirty: false,
    staged_count: 0,
    unstaged_count: 0,
    untracked_count: 0,
  },
};

function DiffProbe() {
  const { left, right } = useGitDiffSides({
    root,
    path,
    old_path: null,
    kind: "working",
    left: { path, rev: "HEAD" },
    right: { path, rev: "WORKTREE" },
  });
  return (
    <output>
      {left.data?.content} / {right.data?.content}
    </output>
  );
}

it("keeps four workspace consumers current without recurring requests for five minutes", async () => {
  const bus = installWorktreeBus(({ topic, scope }) => {
    if (topic === "settings.privacy-policy" && scope.variant === undefined)
      return privacyPolicy;
    const { kind } = variantParams(scope.variant);
    if (topic === "workspace.files") {
      const entry = {
        name: path,
        path: `${root}/${path}`,
        kind: "file",
        size: 9,
        privacy_zone: privacyZone,
      };
      return kind === "search"
        ? {
            entries: [{ ...entry, root, relative_path: path }],
            truncated: false,
            complete: true,
            index_state: "ready",
          }
        : { path: root, entries: [entry], truncated: false };
    }
    if (topic === "workspace.git") {
      if (kind === "diff")
        return {
          roots: [
            {
              root,
              patch: "",
              truncated: false,
              file_identities: {
                [path]: { head: "head-1", index: "head-1", worktree: "work-1" },
              },
            },
          ],
        };
      if (kind === "branches")
        return { roots: [{ root, current: "scratch", branches: [] }] };
      return {
        roots: [
          {
            root,
            branch: "scratch",
            head_detached: false,
            ahead: 0,
            behind: 0,
            staged: [],
            unstaged: [],
            untracked_included: true,
          },
        ],
      };
    }
    if (topic === "workspace.worktrees") {
      if (kind === "diff")
        return {
          id: record.meta.id,
          files: [],
          patch: "",
          stats: { files: 0, additions: 0, deletions: 0 },
        };
      if (kind === "sync") return { id: record.meta.id, status: "idle" };
      return inventorySnapshot({
        project_hash: "test",
        source_workspace_root: root,
        worktrees: [record],
      });
    }
  });
  const applicationRequests: string[] = [];
  server.use(
    ...bus.handlers,
    http.get("*/v1/git/file", ({ request }) => {
      const rev = new URL(request.url).searchParams.get("rev");
      applicationRequests.push(`GET /v1/git/file?rev=${rev}`);
      return HttpResponse.json({
        root,
        path,
        rev,
        exists: true,
        binary: false,
        truncated: false,
        size: 9,
        content: rev,
      });
    }),
    http.all("*/v1/*", ({ request }) => {
      applicationRequests.push(
        `${request.method} ${new URL(request.url).pathname}`,
      );
      return new HttpResponse(null, { status: 404 });
    }),
  );
  const view = renderOnWorktreeBus(
    <>
      <FilesPanel />
      <GitDock />
      <DiffProbe />
      <WorktreeControl />
    </>,
    {
      preloadedState: {
        config: {
          host: "web",
          lspPort: 8123,
          lspUrl: "http://127.0.0.1:8123",
          themeProps: {},
        },
        current_project: { name: "repo", workspaceRoots: [root] },
      },
    },
  );
  try {
    const chatId = view.store.getState().chat.current_thread_id;
    if (!chatId) throw new Error("Test chat was not initialized");
    act(() => {
      view.store.dispatch(setThreadWorktree({ chatId, worktree: record.meta }));
    });
    await screen.findByRole("tree", { name: "Workspace files" });
    await screen.findByText("HEAD / WORKTREE");
    await waitFor(() => {
      expect(
        selectBusProjection(view.store.getState(), {
          topic: "settings.privacy-policy",
        }),
      ).toEqual(privacyPolicy);
    });
    const file = await screen.findByRole("treeitem", { name: path });
    const zoneDot = file.querySelector<HTMLElement>('[data-zone="normal"]');
    if (!zoneDot) throw new Error("Expected the file's privacy indicator");
    await view.user.hover(zoneDot);
    expect(
      await screen.findByRole("tooltip", {
        name: "Zone: normal. Allowed destinations: Workspace provider.",
      }),
    ).toBeVisible();
    fireEvent.change(
      screen.getByRole("combobox", {
        name: "Search project files and folders",
      }),
      { target: { value: "notes" } },
    );
    await screen.findByRole("option", { name: /notes\.md/u });
    await waitFor(() => {
      const interests = bus.controls.flatMap(({ replace }) => replace ?? []);
      expect(
        interests.some(
          ({ topic, scope }) =>
            topic === "workspace.worktrees" &&
            scope.kind === "project" &&
            variantParams(scope.variant).kind === "diff",
        ),
      ).toBe(true);
      expect(
        interests.some(
          ({ topic, scope }) =>
            topic === "workspace.git" &&
            scope.kind === "project" &&
            variantParams(scope.variant).kind === "status",
        ),
      ).toBe(true);
    });
    const before = {
      controls: bus.controls.length,
      connections: bus.requests.length,
      application: [...applicationRequests],
    };
    expect(before.connections).toBe(1);
    expect([...before.application].sort()).toEqual([
      "GET /v1/git/file?rev=HEAD",
      "GET /v1/git/file?rev=WORKTREE",
    ]);
    vi.useFakeTimers();
    for (let beat = 0; beat < 20; beat++) {
      await act(async () => {
        await vi.advanceTimersByTimeAsync(15_000);
        bus.heartbeat();
      });
    }
    act(() => {
      window.dispatchEvent(new Event("focus"));
      window.dispatchEvent(new Event("online"));
      document.dispatchEvent(new Event("visibilitychange"));
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(bus.controls).toHaveLength(before.controls);
    expect(bus.requests).toHaveLength(before.connections);
    expect(applicationRequests).toEqual(before.application);
  } finally {
    view.unmount();
    vi.useRealTimers();
  }
});
