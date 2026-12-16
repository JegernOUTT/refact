import { workspaceExample } from "../../../services/refact/pythonWorkspace.fixture";
import { coreBusFixture } from "../../../__tests__/coreBusFixture";
import {
  startEventBus,
  stopEventBus,
} from "../../../services/refact/eventBus/store";
import { readFileSync } from "node:fs";

import { http, HttpResponse } from "msw";
import { act } from "react-dom/test-utils";
import { afterEach, describe, expect, it, vi } from "vitest";

import {
  createDefaultChatState,
  fireEvent,
  render,
  screen,
  waitFor,
} from "../../../utils/test-utils";
import { server } from "../../../utils/mockServer";
import {
  DOCK_MAX_WIDTH,
  setDockOpen,
  setDockSection,
  workspaceSlice,
} from "../workspaceSlice";
import { updateConfig } from "../../Config/configSlice";
import { activityTestConfig } from "../activitySse.fixture";
import { Dock } from "./Dock";
import sheetStyles from "../../../components/ui/Sheet/Sheet.module.css";
import dockStyles from "./Dock.module.css";
import type { BackgroundAgentSummary } from "../../../services/refact";
import { openTab } from "../workspaceSlice";

const workspace = workspaceSlice.reducer(undefined, setDockOpen(true));
const originalMatchMedia = window.matchMedia;
const dockCss = readFileSync(
  "src/features/Workspace/Dock/Dock.module.css",
  "utf8",
);
function cssBlock(css: string, selector: string): string {
  const escapedSelector = selector.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  return new RegExp(`${escapedSelector} \\{[^}]*\\}`).exec(css)?.[0] ?? "";
}

function mockNarrow(narrow: boolean) {
  Object.defineProperty(window, "matchMedia", {
    configurable: true,
    value: vi.fn(
      (query: string): MediaQueryList => ({
        matches: narrow && query === "(max-width: 767px)",
        media: query,
        onchange: null,
        addEventListener: vi.fn(),
        removeEventListener: vi.fn(),
        addListener: vi.fn(),
        removeListener: vi.fn(),
        dispatchEvent: vi.fn(),
      }),
    ),
  });
}

function stubFileTree() {
  server.use(
    http.get("*/v1/files/tree", () =>
      HttpResponse.json({ path: "", entries: [], truncated: false }),
    ),
  );
}

describe("Dock", () => {
  it("routes Python workspace to the focused chat", async () => {
    mockNarrow(false);
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const bus = coreBusFixture([
      {
        topic: "python.workspace",
        chat_id: chatId,
        payload: { ...workspaceExample, chat_id: chatId },
      },
    ]);
    server.use(...bus.handlers);
    const view = render(<Dock />, {
      preloadedState: { workspace, chat, config: activityTestConfig },
    });
    try {
      view.store.dispatch(openTab(`chat:${chatId}`));
      view.store.dispatch(setDockSection("python"));
      view.store.dispatch(startEventBus());
      await screen.findByText("Session");
      expect(
        bus.controls.flatMap((control) => control.replace ?? []),
      ).toContainEqual({
        topic: "python.workspace",
        scope: { kind: "project", project_id: "project-test", chat_id: chatId },
      });
      expect(screen.getByTestId("workspace-dock-section")).toHaveAttribute(
        "data-section",
        "python",
      );
    } finally {
      view.store.dispatch(stopEventBus());
      bus.close();
    }
  });
  it("opens a discovered unloaded child through the actual dock handler and keeps denied links in place", async () => {
    mockNarrow(false);
    const chat = createDefaultChatState();
    const parentId = chat.current_thread_id;
    const childId = "unloaded-dock-child";
    const deniedId = "denied-dock-child";
    const summary: BackgroundAgentSummary = {
      agent_id: "agent-dock",
      parent_chat_id: parentId,
      child_chat_id: childId,
      kind: "subagent",
      status: "running",
      title: "Unloaded child",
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
    };
    let reads = 0;
    let releaseMetadata!: () => void;
    const metadataResponse = new Promise<void>((resolve) => {
      releaseMetadata = resolve;
    });
    const commands = vi.fn();
    const bus = coreBusFixture([
      {
        topic: "workspace.roots",
        payload: { workspace_roots: [], project_root: null },
      },
      {
        topic: "agents.status",
        chat_id: parentId,
        payload: [
          summary,
          {
            ...summary,
            agent_id: "agent-denied",
            child_chat_id: deniedId,
            title: "Denied child",
          },
        ],
      },
    ]);
    server.use(
      ...bus.handlers,
      http.get(`*/v1/trajectories/${childId}`, async ({ request }) => {
        reads += 1;
        expect(new URL(request.url).search).toBe("?metadata_only=true");
        expect(request.headers.get("authorization")).toBe("Bearer scoped-key");
        await metadataResponse;
        return HttpResponse.json({
          id: childId,
          title: "Stored child",
          model: "",
          mode: "AGENT",
          tool_use: "agent",
        });
      }),
      http.get(`*/v1/trajectories/${deniedId}`, () =>
        HttpResponse.json({ detail: "Access denied" }, { status: 403 }),
      ),
      http.post("*/v1/chats/:id/commands", () => {
        commands();
        return HttpResponse.json({});
      }),
    );
    const view = render(<Dock />, {
      preloadedState: {
        workspace,
        chat,
        config: {
          host: "web",
          dev: true,
          lspPort: 8001,
          apiKey: "scoped-key",
          themeProps: {},
        },
      },
    });
    view.store.dispatch(startEventBus());
    view.store.dispatch(openTab(`chat:${parentId}`));
    view.store.dispatch(setDockSection("agents"));
    await view.user.click(
      await screen.findByRole("button", { name: "Denied child" }),
    );
    expect(await screen.findByRole("alert")).toHaveTextContent("Access denied");
    expect(view.store.getState().chat.current_thread_id).toBe(parentId);
    expect(view.store.getState().chat.threads[deniedId]).toBeUndefined();
    await view.user.click(
      screen.getByRole("button", { name: "Unloaded child" }),
    );
    await waitFor(() => expect(reads).toBe(1));
    expect(screen.queryByText("Opening linked target...")).toBeNull();
    expect(view.store.getState().chat.current_thread_id).toBe(parentId);
    releaseMetadata();
    await waitFor(() =>
      expect(view.store.getState().chat.current_thread_id).toBe(childId),
    );
    expect(view.store.getState().chat.threads[childId]).toMatchObject({
      thread: {
        title: "Stored child",
        parent_id: parentId,
        root_chat_id: parentId,
        link_type: "subagent",
      },
      snapshot_received: false,
    });
    expect(reads).toBe(1);
    expect(commands).not.toHaveBeenCalled();
    view.store.dispatch(stopEventBus());
    bus.close();
  });

  afterEach(() => {
    Object.defineProperty(window, "matchMedia", {
      configurable: true,
      value: originalMatchMedia,
    });
    vi.restoreAllMocks();
  });

  it("clamps a persisted resize width to the dock maximum", () => {
    mockNarrow(false);
    stubFileTree();
    const view = render(<Dock />, { preloadedState: { workspace } });
    const store = view.store;

    const dock = screen.getByTestId("workspace-dock");
    vi.spyOn(dock, "getBoundingClientRect").mockReturnValue({
      x: 0,
      y: 0,
      width: 280,
      height: 600,
      top: 0,
      right: 280,
      bottom: 600,
      left: 0,
      toJSON: () => ({}),
    });
    const splitter = screen.getByRole("separator", {
      name: "Resize workspace dock",
    });
    fireEvent.pointerDown(splitter, { button: 0, clientX: 280 });
    fireEvent.pointerMove(window, { clientX: 900 });
    fireEvent.pointerUp(window, { clientX: 900 });

    expect(store.getState().workspace.dock?.width).toBe(DOCK_MAX_WIDTH);
  });

  it("clamps a persisted resize width to the dock minimum", () => {
    mockNarrow(false);
    stubFileTree();
    const view = render(<Dock />, { preloadedState: { workspace } });

    const dock = screen.getByTestId("workspace-dock");
    vi.spyOn(dock, "getBoundingClientRect").mockReturnValue({
      x: 0,
      y: 0,
      width: 280,
      height: 600,
      top: 0,
      right: 280,
      bottom: 600,
      left: 0,
      toJSON: () => ({}),
    });
    const splitter = screen.getByRole("separator", {
      name: "Resize workspace dock",
    });
    fireEvent.pointerDown(splitter, { button: 0, clientX: 280 });
    fireEvent.pointerMove(window, { clientX: 0 });
    fireEvent.pointerUp(window, { clientX: 0 });

    expect(view.store.getState().workspace.dock?.width).toBe(240);
  });

  it("unmounts the wide dock once the collapse animation settles", async () => {
    mockNarrow(false);
    stubFileTree();
    const view = render(<Dock />, { preloadedState: { workspace } });

    expect(screen.getByTestId("workspace-dock")).toBeInTheDocument();
    view.store.dispatch(setDockOpen(false));

    await waitFor(() => {
      expect(screen.queryByTestId("workspace-dock")).toBeNull();
    });
  });

  it("renders the requested section body for each dock section", async () => {
    mockNarrow(false);
    stubFileTree();
    const bus = coreBusFixture([
      {
        topic: "workspace.roots",
        payload: { workspace_roots: [], project_root: null },
      },
      { topic: "workspace.git", payload: { roots: [] } },
    ]);
    server.use(...bus.handlers);
    const view = render(<Dock />, {
      preloadedState: { workspace, config: activityTestConfig },
    });

    view.store.dispatch(startEventBus());
    try {
      expect(screen.getByTestId("workspace-dock-section")).toHaveAttribute(
        "data-section",
        "files",
      );

      view.store.dispatch(setDockSection("git"));
      await waitFor(() => {
        expect(screen.getByTestId("workspace-dock-section")).toHaveAttribute(
          "data-section",
          "git",
        );
      });
      expect(
        await screen.findByText("No git repository found in this workspace."),
      ).toBeInTheDocument();

      view.store.dispatch(setDockSection("agents"));
      await waitFor(() => {
        expect(screen.getByTestId("workspace-dock-section")).toHaveAttribute(
          "data-section",
          "agents",
        );
      });

      view.store.dispatch(setDockSection("activity"));
      await waitFor(() => {
        expect(screen.getByTestId("workspace-dock-section")).toHaveAttribute(
          "data-section",
          "activity",
        );
      });
    } finally {
      view.store.dispatch(stopEventBus());
      bus.close();
    }
  });

  it("falls back to the first available section when the stored one is gone", async () => {
    mockNarrow(false);
    stubFileTree();
    const view = render(<Dock />, {
      preloadedState: {
        workspace,
        config: {
          host: "web",
          lspPort: 8001,
          themeProps: { appearance: "dark" },
          capabilities: { filesPanel: false, gitPanel: true },
        },
      },
    });

    await waitFor(() => {
      expect(screen.getByTestId("workspace-dock-section")).toHaveAttribute(
        "data-section",
        "git",
      );
    });
    expect(view.store.getState().workspace.dock?.section).toBe("git");
  });

  it("keeps agents and active chats available with no panel capabilities", async () => {
    mockNarrow(false);
    stubFileTree();
    const view = render(<Dock />, { preloadedState: { workspace } });
    view.store.dispatch(
      updateConfig({
        capabilities: {
          filesPanel: false,
          gitPanel: false,
          terminalPanel: false,
        },
      }),
    );

    await waitFor(() => {
      expect(screen.getByTestId("workspace-dock-section")).toHaveAttribute(
        "data-section",
        "agents",
      );
    });
  });

  it("uses a Sheet on narrow viewports and follows explicit open state", async () => {
    mockNarrow(true);
    stubFileTree();
    const view = render(<Dock />, { preloadedState: { workspace } });
    expect(await screen.findByRole("dialog")).toBeInTheDocument();
    view.store.dispatch(setDockOpen(false));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  });

  it("keeps the narrow dock through its exit and ignores a previous close after reopening", async () => {
    mockNarrow(true);
    stubFileTree();
    const view = render(<Dock />, { preloadedState: { workspace } });
    const sheet = await screen.findByRole("dialog");
    const animation = () =>
      Object.assign(new EventTarget(), {
        animationName: dockStyles["dock-sheet-out"],
        playState: "running",
      });
    const first = animation();
    const second = animation();
    let current = first;
    Object.defineProperty(sheet, "getAnimations", { value: () => [current] });
    const toggle = (open: boolean) => {
      act(() => {
        view.store.dispatch(setDockOpen(open));
      });
    };
    vi.useFakeTimers();
    try {
      toggle(false);
      act(() => {
        vi.advanceTimersByTime(500);
      });
      expect(sheet).toBeInTheDocument();
      toggle(true);
      current = second;
      toggle(false);
      act(() => {
        first.dispatchEvent(new Event("finish"));
      });
      expect(sheet).toBeInTheDocument();
      act(() => {
        second.dispatchEvent(new Event("cancel"));
      });
      expect(sheet).not.toBeInTheDocument();
    } finally {
      vi.useRealTimers();
    }
  });

  it("offers a visible close control inside the narrow Sheet", async () => {
    mockNarrow(true);
    stubFileTree();
    const view = render(<Dock />);
    expect(screen.queryByRole("dialog")).toBeNull();
    view.store.dispatch(setDockOpen(true));
    const close = await screen.findByRole("button", {
      name: "Close workspace panel",
    });
    fireEvent.click(close);
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(view.store.getState().workspace.dock?.open).toBe(false);
  });

  it("uses the full narrow viewport without changing shared Sheet defaults", async () => {
    expect(cssBlock(dockCss, ".sheet.sheet")).toContain("inset: 0");
    expect(cssBlock(dockCss, ".sheet.sheet")).toContain("width: 100%");
    expect(cssBlock(dockCss, ".sheet.sheet")).toContain("max-height: 100dvh");
    expect(cssBlock(dockCss, ".sheet .panelInner")).toContain("width: 100%");
    mockNarrow(true);
    stubFileTree();
    const view = render(<Dock />);
    expect(screen.queryByRole("dialog")).toBeNull();
    view.store.dispatch(setDockOpen(true));
    expect(await screen.findByRole("dialog")).toHaveClass(dockStyles.sheet);
    expect(document.querySelector(`.${sheetStyles.overlay}`)).toBeNull();
    expect(document.body.style.pointerEvents).not.toBe("none");
  });
});
