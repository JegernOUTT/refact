import { http, HttpResponse } from "msw";
import { afterEach, describe, expect, it, onTestFinished } from "vitest";

import type { AppStore } from "../../../app/store";
import {
  startEventBus,
  stopEventBus,
} from "../../../services/refact/eventBus/store";
import { act } from "react-dom/test-utils";
import { render, screen, waitFor } from "../../../utils/test-utils";
import { server } from "../../../utils/mockServer";
import { FilesPanel } from "./FilesPanel";
import { variantParams, workspaceBusFixture } from "./workspaceBusFixture";

const tree = (path: string, entries: unknown[]) => ({
  path,
  entries,
  truncated: false,
});
const file = (path: string) => ({
  path,
  name: path.split("/").at(-1),
  kind: "file",
  size: 4,
});

let busStore: AppStore | undefined;

function renderExplorer(entries: unknown[]) {
  const treePaths: string[] = [];
  const bus = workspaceBusFixture(({ topic, scope }) => {
    const { kind, params } = variantParams(scope.variant);
    if (topic !== "workspace.files" || kind !== "tree") return undefined;
    const path = params.get("path") ?? "";
    treePaths.push(path);
    return tree(path, entries);
  });
  server.use(...bus.handlers);
  onTestFinished(() => bus.close());
  const view = render(<FilesPanel />, {
    preloadedState: {
      config: {
        host: "web",
        lspPort: 8123,
        lspUrl: "http://127.0.0.1:8123",
        themeProps: {},
      },
      current_project: { name: "worktree", workspaceRoots: ["/worktree"] },
    },
  });
  busStore = view.store;
  act(() => {
    view.store.dispatch(startEventBus());
  });
  return { ...view, treePaths };
}

describe("explicit folder browsing", () => {
  afterEach(() => {
    act(() => {
      busStore?.dispatch(stopEventBus());
    });
    busStore = undefined;
  });

  it("validates folder paths and navigates to the parent without changing workspace roots", async () => {
    const requests: string[] = [];
    server.use(
      http.get("*/v1/privacy/policy", () =>
        HttpResponse.json({ policy: { zones: [] }, destinations: [] }),
      ),
      http.post("*/v1/files/browse", async ({ request }) => {
        const { path } = (await request.json()) as { path: string };
        requests.push(path);
        return HttpResponse.json(tree(path, []));
      }),
    );
    const { user, store } = renderExplorer([]);
    await user.click(screen.getByRole("button", { name: "More options" }));
    await user.click(screen.getByRole("menuitem", { name: "Browse folder…" }));
    const input = screen.getByRole("textbox", { name: "Absolute file path" });
    const browse = screen.getByRole("button", { name: "Browse folder" });
    expect(screen.queryByRole("button", { name: "Parent folder" })).toBeNull();
    await user.type(input, "relative");
    await user.click(browse);
    expect(screen.getByRole("alert")).toHaveTextContent("Use an absolute path");
    expect(input).toHaveAttribute("aria-invalid", "true");
    expect(requests).toEqual([]);
    await user.clear(input);
    await user.type(input, "/outside/nested");
    expect(screen.queryByRole("alert")).toBeNull();
    browse.focus();
    await user.keyboard("{Enter}");
    await waitFor(() => expect(requests).toContain("/outside/nested"));
    await user.click(screen.getByRole("button", { name: "Parent folder" }));
    await waitFor(() => expect(requests).toContain("/outside"));
    expect(store.getState().current_project.workspaceRoots).toEqual([
      "/worktree",
    ]);
    await user.click(screen.getByRole("button", { name: "Current worktree" }));
    expect(screen.queryByRole("button", { name: "Parent folder" })).toBeNull();
  });

  it("browses root and descendants through POST, opens external files manually, and restores the worktree", async () => {
    const requests: string[] = [];
    server.use(
      http.get("*/v1/privacy/policy", () =>
        HttpResponse.json({ policy: { zones: [] }, destinations: [] }),
      ),
      http.post("*/v1/files/browse", async ({ request }) => {
        const { path } = (await request.json()) as { path: string };
        requests.push(path);
        return HttpResponse.json(
          tree(
            path,
            path === "/"
              ? [{ path: "/outside", name: "outside", kind: "dir", size: null }]
              : [file("/outside/notes.txt")],
          ),
        );
      }),
    );
    const { user, store, treePaths } = renderExplorer([
      file("/worktree/current.txt"),
    ]);
    expect(
      await screen.findByRole("treeitem", { name: "current.txt" }),
    ).toBeVisible();
    await user.click(screen.getByRole("button", { name: "More options" }));
    await user.click(screen.getByRole("menuitem", { name: "Browse folder…" }));
    await user.type(
      screen.getByRole("textbox", { name: "Absolute file path" }),
      "/",
    );
    await user.click(screen.getByRole("button", { name: "Browse folder" }));
    await user.click(await screen.findByRole("treeitem", { name: "outside" }));
    await user.click(
      await screen.findByRole("treeitem", { name: "notes.txt" }),
    );
    expect(store.getState().filesPanel.viewerTarget).toEqual({
      path: "/outside/notes.txt",
      manual: true,
    });
    expect(requests).toEqual(["/", "/outside"]);
    expect(treePaths).toEqual(["/worktree"]);
    expect(store.getState().current_project.workspaceRoots).toEqual([
      "/worktree",
    ]);
    expect(
      screen.getByRole("button", { name: "Parent folder" }),
    ).toBeDisabled();
    await user.click(screen.getByRole("button", { name: "Current worktree" }));
    await waitFor(() =>
      expect(
        screen.getByRole("treeitem", { name: "current.txt" }),
      ).toBeVisible(),
    );
    expect(screen.queryByRole("treeitem", { name: "notes.txt" })).toBeNull();
  });
});
