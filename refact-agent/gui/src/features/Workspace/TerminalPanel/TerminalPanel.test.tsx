import { readFileSync } from "node:fs";

import { screen, waitFor } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { act } from "react-dom/test-utils";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import {
  execEventBus,
  execRow,
  execSnapshot,
} from "../../../__fixtures__/execEventBus";
import type { AppStore } from "../../../app/store";
import {
  startEventBus,
  stopEventBus,
} from "../../../services/refact/eventBus/store";
import type { ExecProcessSnapshot } from "../../../services/refact/exec";
import type { ChatMessage } from "../../../services/refact/types";
import { render } from "../../../utils/test-utils";
import { server } from "../../../utils/mockServer";
import { updateConfig } from "../../Config/configSlice";
import { applyChatEvent, createChatWithId } from "../../Chat/Thread";
import { makeSurfaceKey } from "../surfaceKey";
import {
  DRAWER_DEFAULT_HEIGHT,
  DRAWER_MIN_HEIGHT,
  openTab,
  selectWorkspaceDrawer,
  setDrawerHeight,
} from "../workspaceSlice";
import { TerminalPanel } from "./TerminalPanel";
import {
  selectActiveTerminalProcessId,
  selectTerminalSessions,
  selectTerminalWorkbenchOpen,
  setTerminalWorkbenchOpen,
} from "./terminalSlice";

const stores: AppStore[] = [];
let bus: ReturnType<typeof execEventBus>;
const resize = http.post("*/v1/exec/:processId/resize", () =>
  HttpResponse.json({}),
);
const twoSessions = [execRow("first-123456"), execRow("second-12345")];
function mockList(
  list: (
    chatId?: string,
    reset?: boolean,
  ) => ExecProcessSnapshot[] | "unavailable" | undefined = () => [],
) {
  bus = execEventBus((key, reset) => {
    if (key.scope.kind !== "project") return;
    if (key.topic === "exec.list") {
      const processes = list(key.scope.chat_id, reset);
      if (processes === "unavailable")
        return { type: "unavailable", payload: { code: "unavailable" } };
      return processes
        ? { type: "snapshot", payload: { processes } }
        : undefined;
    }
    if (key.topic === "exec.process" && key.scope.resource_id) {
      const mode = key.scope.variant === "raw" ? "raw" : "transcript";
      const { resource_id } = key.scope;
      const process = list(key.scope.chat_id, reset);
      const row = Array.isArray(process)
        ? process.find(({ process_id }) => process_id === resource_id)
        : undefined;
      return {
        type: "snapshot",
        payload: execSnapshot(row ?? execRow(key.scope.resource_id), mode),
      };
    }
  });
  server.use(...bus.handlers, resize);
}
function processInterests() {
  return bus
    .keys()
    .filter((key) => key.topic === "exec.process")
    .map(({ scope }) =>
      scope.kind === "project" ? scope.resource_id : undefined,
    );
}
function listInterest(chatId: string) {
  const key = bus
    .keys()
    .find(
      ({ topic, scope }) =>
        topic === "exec.list" &&
        scope.kind === "project" &&
        scope.chat_id === chatId,
    );
  if (!key) throw new Error(`Missing list interest for ${chatId}`);
  return key;
}

const CONFIG_STATE = {
  config: {
    host: "web" as const,
    lspPort: 8001,
    engineServed: true,
    apiKey: null,
    themeProps: {},
  },
};

const terminalPanelCss = readFileSync(
  "src/features/Workspace/TerminalPanel/TerminalPanel.module.css",
  "utf8",
);

function renderTerminalPanel(chatId = "chat-a") {
  const view = render(<TerminalPanel chatId={chatId} />, {
    preloadedState: {
      ...CONFIG_STATE,
      current_project: {
        name: "workspace",
        workspaceRoots: ["/project"],
      },
    },
  });
  view.store.dispatch(
    createChatWithId({
      id: "chat-a",
      worktree: {
        id: "worktree-a",
        kind: "task_agent",
        root: "/worktrees/chat-a",
        source_workspace_root: "/project",
        repo_root: "/project",
        enforce: true,
      },
    }),
  );
  view.store.dispatch(openTab(makeSurfaceKey("chat", "chat-a")));
  stores.push(view.store);
  view.store.dispatch(startEventBus());
  return view;
}

function addChat(view: ReturnType<typeof renderTerminalPanel>, id: string) {
  view.store.dispatch(
    createChatWithId({
      id,
      worktree: {
        id: `worktree-${id}`,
        kind: "task_agent",
        root: `/worktrees/${id}`,
        source_workspace_root: "/project",
        repo_root: "/project",
        enforce: true,
      },
    }),
  );
  view.store.dispatch(openTab(makeSurfaceKey("chat", id)));
}

function openWorkbench(
  view: ReturnType<typeof renderTerminalPanel>,
  chatId = "chat-a",
) {
  view.store.dispatch(setTerminalWorkbenchOpen({ chatId, open: true }));
}

function processCompleted(processId: string, description: string, seq: string) {
  return applyChatEvent({
    chat_id: "chat-a",
    seq,
    type: "message_added",
    index: Number(seq) - 2,
    message: {
      message_id: `completed-${processId}`,
      role: "event",
      content: `Background process '${description}' exited (exit 0)`,
      event: {
        subkind: "process_completed",
        source: "exec.registry",
        payload: {
          process_id: processId,
          status: "exited",
          exit_code: 0,
          duration_ms: 1234,
          short_description: description,
          mode: "background",
          push: "none",
        },
      },
    } as ChatMessage,
  });
}

describe("TerminalPanel", () => {
  beforeEach(() => {
    mockList();
    vi.spyOn(window, "confirm").mockReturnValue(true);
  });

  afterEach(() => {
    for (const store of stores.splice(0)) store.dispatch(stopEventBus());
    bus.close();
    vi.useRealTimers();
  });

  test("sizes the expand-grid body from the persisted drawer height", () => {
    const bodyRule = terminalPanelCss.match(/\.body\s*\{([^}]*)\}/u)?.[1];

    expect(bodyRule).toMatch(/block-size:\s*var\(--rf-terminal-h\)/u);
    expect(bodyRule).not.toMatch(/\bflex\s*:/u);
    expect(terminalPanelCss).toMatch(
      /\.body\[hidden\]\s*\{[^}]*display:\s*none/u,
    );
  });

  test("resizes the workbench from the separator and persists the height", async () => {
    const view = renderTerminalPanel();
    openWorkbench(view);

    const separator = await screen.findByRole("separator", {
      name: "Resize terminal",
    });
    const panel = screen.getByRole("region", {
      name: "Terminal workbench for chat-a",
    });
    expect(panel.style.getPropertyValue("--rf-terminal-h")).toBe(
      `${DRAWER_DEFAULT_HEIGHT}px`,
    );
    expect(separator).toHaveAttribute(
      "aria-valuenow",
      String(DRAWER_DEFAULT_HEIGHT),
    );

    separator.focus();
    await view.user.keyboard("{ArrowUp}");
    const grown = selectWorkspaceDrawer(view.store.getState()).height;
    expect(grown).toBeGreaterThan(DRAWER_DEFAULT_HEIGHT);
    expect(panel.style.getPropertyValue("--rf-terminal-h")).toBe(`${grown}px`);

    act(() => {
      view.store.dispatch(setDrawerHeight(DRAWER_MIN_HEIGHT));
    });
    await view.user.keyboard("{ArrowDown}");
    expect(selectWorkspaceDrawer(view.store.getState()).height).toBe(
      DRAWER_MIN_HEIGHT,
    );

    await view.user.click(screen.getByRole("button", { name: /^Terminal$/ }));
    expect(
      screen.queryByRole("separator", { name: "Resize terminal" }),
    ).toBeNull();
  });

  test("reattaches both process types and subscribes only to the active process", async () => {
    mockList(() => [
      execRow("reattach-123456"),
      execRow("background", { command_preview: "task", tty: false }),
    ]);

    const view = renderTerminalPanel();
    openWorkbench(view);

    expect(
      await screen.findByRole("tab", { name: /\/bin\/zsh · reattach/i }),
    ).toBeVisible();
    const backgroundTab = screen.getByRole("tab", {
      name: /task · backgrou/i,
    });
    expect(backgroundTab).toBeVisible();
    expect(listInterest("chat-a")).toBeDefined();
    await waitFor(() => expect(processInterests()).toHaveLength(1));
    expect(screen.queryByText("Read-only")).toBeNull();
    await view.user.click(backgroundTab);
    expect(screen.getByText("Read-only")).toBeVisible();
    await waitFor(() =>
      expect(bus.keys()).toContainEqual(
        expect.objectContaining({
          topic: "exec.process",
          scope: expect.objectContaining({
            chat_id: "chat-a",
            resource_id: "background",
            variant: "transcript",
          }) as unknown,
        }),
      ),
    );
  });

  test("immediately closes completed process tabs, including the selected tab and a collapsed background tab", async () => {
    mockList(() => [
      execRow("hidden-task", { command_preview: "hidden task", tty: false }),
      execRow("fallback-task", {
        command_preview: "fallback task",
        tty: false,
      }),
    ]);

    const view = renderTerminalPanel();
    const fallback = await screen.findByRole("tab", { name: /fallback task/i });
    const hidden = screen.getByRole("tab", { name: /hidden task/i });

    view.store.dispatch(
      applyChatEvent({
        chat_id: "chat-a",
        seq: "1",
        type: "exec_process_spawned",
        process: {
          process_id: "tool-1234",
          command_preview: "git status",
          mode: "background",
          tty: false,
          status: "running",
          started_at: 1,
        },
      }),
    );

    const selected = await screen.findByRole("tab", {
      name: /git status · tool-123/i,
    });
    await view.user.click(selected);
    expect(selected).toHaveAttribute("aria-selected", "true");
    expect(selected).toHaveAttribute("aria-expanded", "true");
    expect(selected).toHaveTextContent("running");

    act(() => {
      view.store.dispatch(processCompleted("tool-1234", "git status", "2"));
      const state = view.store.getState();
      expect(
        selectTerminalSessions(state, "chat-a").map((s) => s.process_id),
      ).not.toContain("tool-1234");
      expect(selectActiveTerminalProcessId(state, "chat-a")).toBe(
        "fallback-task",
      );
    });
    expect(selected).not.toBeInTheDocument();
    expect(fallback).toHaveAttribute("aria-selected", "true");
    expect(fallback).toHaveAttribute("aria-expanded", "true");

    await view.user.click(screen.getByRole("button", { name: /^Terminal$/ }));
    expect(hidden).toHaveAttribute("aria-expanded", "false");
    expect(hidden).toHaveAttribute("aria-selected", "false");
    act(() => {
      view.store.dispatch(processCompleted("hidden-task", "hidden task", "3"));
    });
    expect(hidden).not.toBeInTheDocument();
    expect(fallback).toHaveAttribute("aria-selected", "true");
    expect(fallback).toHaveAttribute("aria-expanded", "false");
  });

  test("immediately closes a collapsed foreground tab from the tool result", async () => {
    mockList(() => [
      execRow("foreground-task", { command_preview: "pwd", tty: false }),
    ]);

    const { store } = renderTerminalPanel();
    const tab = await screen.findByRole("tab", { name: /pwd · foregrou/i });
    expect(tab).toHaveAttribute("aria-expanded", "false");

    act(() => {
      store.dispatch(
        applyChatEvent({
          chat_id: "chat-a",
          seq: "1",
          type: "message_added",
          index: 0,
          message: {
            message_id: "result-foreground-task",
            role: "tool",
            tool_call_id: "call-foreground-task",
            content: "/project",
            exec: {
              process_id: "foreground-task",
              status: "exited",
              mode: "foreground",
              exit_code: 0,
            },
          } as ChatMessage,
        }),
      );
      expect(selectTerminalSessions(store.getState(), "chat-a")).toEqual([]);
    });
    expect(tab).not.toBeInTheDocument();
  });

  test("keeps a live spawn when mount reconciliation resolves afterward", async () => {
    mockList(() => undefined);
    const view = renderTerminalPanel();
    openWorkbench(view);
    await waitFor(() => expect(listInterest("chat-a")).toBeDefined());

    view.store.dispatch(
      applyChatEvent({
        chat_id: "chat-a",
        seq: "1",
        type: "exec_process_spawned",
        process: {
          process_id: "quick-123",
          command_preview: "pwd",
          mode: "foreground",
          tty: false,
          status: "running",
          started_at: 1,
        },
      }),
    );
    await screen.findByRole("tab", { name: /pwd · quick-12/i });

    bus.publish(listInterest("chat-a"), {
      type: "snapshot",
      payload: { processes: [] },
    });
    await waitFor(() =>
      expect(screen.queryByText("Finding terminal sessions…")).toBeNull(),
    );

    expect(screen.getByRole("tab", { name: /pwd · quick-12/i })).toBeVisible();
  });

  test.each(["live event", "snapshot"] as const)(
    "does not resurrect a completed process from a %s when a stale list resolves",
    async (source) => {
      mockList(() => undefined);
      const view = renderTerminalPanel();
      await waitFor(() => expect(listInterest("chat-a")).toBeDefined());

      const completion = processCompleted("stale-task", "stale task", "2");
      if (source === "live event") {
        view.store.dispatch(
          applyChatEvent({
            chat_id: "chat-a",
            seq: "1",
            type: "exec_process_spawned",
            process: {
              process_id: "stale-task",
              command_preview: "stale task",
              mode: "background",
              tty: false,
              status: "running",
              started_at: 1,
            },
          }),
        );
        await screen.findByRole("tab", { name: /stale task/i });
      }
      act(() => {
        if (source === "live event") {
          view.store.dispatch(completion);
          return;
        }
        if (completion.payload.type !== "message_added")
          throw new Error("Expected completion message");
        view.store.dispatch(
          applyChatEvent({
            chat_id: "chat-a",
            seq: "2",
            type: "snapshot",
            thread: {
              id: "chat-a",
              title: "Test",
              model: "test-model",
              mode: "AGENT",
              tool_use: "agent",
              boost_reasoning: false,
              context_tokens_cap: null,
              include_project_info: true,
              is_title_generated: false,
            },
            runtime: {
              state: "idle",
              paused: false,
              error: null,
              queue_size: 0,
              pause_reasons: [],
              queued_items: [],
            },
            messages: [completion.payload.message],
            background_agents: [],
          }),
        );
      });
      expect(screen.queryByRole("tab", { name: /stale task/i })).toBeNull();

      bus.publish(listInterest("chat-a"), {
        type: "snapshot",
        payload: {
          processes: [
            execRow("stale-task", {
              command_preview: "stale task",
              tty: false,
            }),
            execRow("live-task", { command_preview: "live task", tty: false }),
          ],
        },
      });
      expect(
        await screen.findByRole("tab", { name: /live task/i }),
      ).toBeVisible();
      expect(screen.queryByRole("tab", { name: /stale task/i })).toBeNull();
    },
  );

  test("closes transports while switching tabs and collapsing", async () => {
    mockList(() => twoSessions);

    const view = renderTerminalPanel();
    openWorkbench(view);
    const { container, user } = view;
    await screen.findByRole("tab", { name: /\/bin\/zsh · first/i });
    await waitFor(() => expect(processInterests()).toHaveLength(1));
    expect(
      container.querySelector('[data-terminal-process-id="first-123456"]'),
    ).toBeInTheDocument();
    expect(
      container.querySelector('[data-terminal-process-id="second-12345"]'),
    ).not.toBeInTheDocument();

    await user.click(screen.getByRole("tab", { name: /\/bin\/zsh · second/i }));
    await waitFor(() => expect(processInterests()).toEqual(["second-12345"]));
    expect(
      container.querySelector('[data-terminal-process-id="first-123456"]'),
    ).not.toBeInTheDocument();
    expect(
      container.querySelector('[data-terminal-process-id="second-12345"]'),
    ).toBeInTheDocument();

    await user.click(screen.getByRole("tab", { name: /\/bin\/zsh · second/i }));
    await waitFor(() => expect(processInterests()).toEqual([]));
    expect(container.querySelector("[data-terminal-process-id]")).toBeNull();
  });

  test("links tab panels and supports roving terminal tab keys", async () => {
    mockList(() => [...twoSessions, execRow("third-123456")]);

    const view = renderTerminalPanel();
    openWorkbench(view);
    const tabs = await screen.findAllByRole("tab");
    const first = tabs[0];
    const second = tabs[1];
    const third = tabs[2];

    expect(first).toHaveAttribute("tabindex", "0");
    expect(second).toHaveAttribute("tabindex", "-1");
    expect(
      document.getElementById(first.getAttribute("aria-controls") ?? ""),
    ).toHaveAttribute("role", "tabpanel");
    expect(first.id).toBe(
      document
        .getElementById(first.getAttribute("aria-controls") ?? "")
        ?.getAttribute("aria-labelledby"),
    );

    first.focus();
    await view.user.keyboard("{ArrowRight}");
    expect(second).toHaveFocus();
    expect(second).toHaveAttribute("aria-selected", "false");
    expect(first).toHaveAttribute("aria-selected", "true");
    expect(first).toHaveAttribute("tabindex", "-1");

    await view.user.keyboard("{End}");
    expect(third).toHaveFocus();
    await view.user.keyboard("{Home}");
    expect(first).toHaveFocus();
    await view.user.keyboard("{ArrowLeft}");
    expect(third).toHaveFocus();
    await view.user.keyboard("{Enter}");
    expect(third).toHaveAttribute("aria-selected", "true");
    expect(screen.getByLabelText("Terminal input")).toHaveFocus();
    await view.user.click(third);
    expect(screen.queryByLabelText("Terminal input")).toBeNull();
    await view.user.click(third);
    expect(await screen.findByLabelText("Terminal input")).toHaveFocus();
  });

  test("reattaches only live list entries without opening hidden transports", async () => {
    mockList(() =>
      (
        [
          "starting",
          "running",
          "exited",
          "failed",
          "killed",
          "timed_out",
          "sandbox_launcher_failed",
        ] as const
      ).map((status) =>
        execRow(`${status}-1234`, {
          status,
          command_preview: `${status}-shell`,
        }),
      ),
    );

    renderTerminalPanel();

    expect(
      await screen.findByRole("tab", { name: /starting-shell · starting/i }),
    ).toBeVisible();
    expect(screen.getByRole("tab", { name: /running-shell/i })).toBeVisible();
    expect(screen.getAllByRole("tab")).toHaveLength(2);
    expect(processInterests()).toEqual([]);
  });

  test("immediately closes an interactive tab on a process status delta", async () => {
    const row = execRow("live-shell-1");
    mockList(() => [row]);

    const view = renderTerminalPanel();
    openWorkbench(view);
    const tab = await screen.findByRole("tab", { name: /\/bin\/zsh/i });
    await waitFor(() => expect(processInterests()).toHaveLength(1));
    const key = bus.keys().find(({ topic }) => topic === "exec.process");
    if (!key) throw new Error("Missing process interest");
    bus.publish(key, {
      type: "delta",
      payload: {
        type: "status",
        process: {
          ...row,
          status: "exited",
          exit_code: 0,
          ended_at_ms: Date.now(),
        },
      },
    });
    await waitFor(() => expect(tab).not.toBeInTheDocument());
    expect(screen.getByText("No terminal sessions")).toBeVisible();
    await waitFor(() => expect(processInterests()).toEqual([]));
  });

  test("keeps two explicit chat workbenches isolated", async () => {
    mockList((chatId) =>
      chatId ? [execRow(`${chatId}-process`, { command_preview: chatId })] : [],
    );

    const view = renderTerminalPanel("chat-a");
    addChat(view, "chat-b");
    view.rerender(
      <>
        <TerminalPanel chatId="chat-a" />
        <TerminalPanel chatId="chat-b" />
      </>,
    );
    openWorkbench(view, "chat-a");
    openWorkbench(view, "chat-b");

    expect(
      await screen.findByRole("tab", { name: /chat-b · chat-b-p/i }),
    ).toBeVisible();
    expect(
      await screen.findByRole("tab", { name: /chat-a · chat-a-p/i }),
    ).toBeVisible();
    expect(screen.getAllByLabelText("Terminal sessions")).toHaveLength(2);
    expect(listInterest("chat-a")).toBeDefined();
    expect(listInterest("chat-b")).toBeDefined();
  });

  test("keeps the collapsed body out of the accessibility tree", async () => {
    const { user } = renderTerminalPanel();

    const toggle = screen.getByRole("button", { name: /^Terminal$/ });
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(
      screen.queryByRole("heading", { name: "No terminal sessions" }),
    ).toBeNull();

    await user.click(toggle);

    const emptyTitle = await screen.findByText("No terminal sessions");
    expect(emptyTitle).toBeVisible();

    await user.click(toggle);

    expect(
      screen.queryByRole("heading", { name: "No terminal sessions" }),
    ).toBeNull();
    expect(toggle).toHaveAttribute("aria-expanded", "false");
  });

  describe("tab toggling", () => {
    function useTwoSessions() {
      mockList(() => twoSessions);
    }

    test("a tab expands a collapsed panel and activates itself", async () => {
      useTwoSessions();
      const { user, store } = renderTerminalPanel();
      const second = await screen.findByRole("tab", { name: /second/i });
      expect(second).toHaveAttribute("aria-expanded", "false");

      await user.click(second);

      expect(second).toHaveAttribute("aria-expanded", "true");
      expect(second).toHaveAttribute("aria-selected", "true");
      expect(selectTerminalWorkbenchOpen(store.getState(), "chat-a")).toBe(
        true,
      );
    });

    test("double-clicking a tab opens the panel once", async () => {
      useTwoSessions();
      const { user, store } = renderTerminalPanel();
      const second = await screen.findByRole("tab", { name: /second/i });

      await user.dblClick(second);

      expect(second).toHaveAttribute("aria-expanded", "true");
      expect(second).toHaveAttribute("aria-selected", "true");
      expect(selectTerminalWorkbenchOpen(store.getState(), "chat-a")).toBe(
        true,
      );
    });

    test("the active tab collapses an expanded panel", async () => {
      useTwoSessions();
      const view = renderTerminalPanel();
      openWorkbench(view);
      const first = await screen.findByRole("tab", { name: /first/i });
      expect(first).toHaveAttribute("aria-selected", "true");
      expect(first).toHaveAttribute("aria-expanded", "true");

      await view.user.click(first);

      expect(first).toHaveAttribute("aria-expanded", "false");
      expect(first).toHaveAttribute("aria-selected", "true");
      expect(screen.queryByRole("separator")).toBeNull();
    });

    test("another tab switches and keeps the panel expanded", async () => {
      useTwoSessions();
      const view = renderTerminalPanel();
      openWorkbench(view);
      const first = await screen.findByRole("tab", { name: /first/i });
      const second = screen.getByRole("tab", { name: /second/i });

      await view.user.click(second);

      expect(second).toHaveAttribute("aria-selected", "true");
      expect(first).toHaveAttribute("aria-selected", "false");
      expect(second).toHaveAttribute("aria-expanded", "true");
      expect(
        screen.getByRole("separator", { name: "Resize terminal" }),
      ).toBeVisible();
    });

    test("Enter and Space on a tab toggle the panel", async () => {
      useTwoSessions();
      const view = renderTerminalPanel();
      openWorkbench(view);
      const first = await screen.findByRole("tab", { name: /first/i });

      first.focus();
      await view.user.keyboard("{Enter}");
      expect(first).toHaveAttribute("aria-expanded", "false");
      await view.user.keyboard(" ");
      expect(first).toHaveAttribute("aria-expanded", "true");
    });

    test("closing a tab does not toggle the panel", async () => {
      useTwoSessions();
      server.use(
        http.post("*/v1/exec/:processId/kill", () => HttpResponse.json({})),
      );
      const view = renderTerminalPanel();
      openWorkbench(view);
      const first = await screen.findByRole("tab", { name: /first/i });

      await view.user.click(
        screen.getByRole("button", { name: /^Close .*first/i }),
      );

      await waitFor(() =>
        expect(screen.queryByRole("tab", { name: /first/i })).toBeNull(),
      );
      expect(screen.getByRole("tab", { name: /second/i })).toHaveAttribute(
        "aria-expanded",
        "true",
      );
      expect(first).not.toBeInTheDocument();
    });

    test("the Terminal title toggles the panel and exposes its state", async () => {
      useTwoSessions();
      const { user } = renderTerminalPanel();
      const title = screen.getByRole("button", { name: /^Terminal$/ });
      expect(title).toHaveAttribute("aria-expanded", "false");

      await user.click(title);
      expect(title).toHaveAttribute("aria-expanded", "true");
      await user.click(title);
      expect(title).toHaveAttribute("aria-expanded", "false");
    });

    test("New terminal expands a collapsed panel", async () => {
      useTwoSessions();
      server.use(
        http.post("*/v1/exec/spawn", () =>
          HttpResponse.json({
            process_id: "spawned-1234",
            status: "running",
            command_preview: "/bin/zsh",
          }),
        ),
      );
      const { user } = renderTerminalPanel();
      await screen.findByRole("tab", { name: /first/i });
      expect(screen.queryByRole("separator")).toBeNull();

      await user.click(screen.getByRole("button", { name: "New terminal" }));

      expect(
        await screen.findByRole("tab", { name: /spawned/i }),
      ).toHaveAttribute("aria-expanded", "true");
      expect(
        screen.getByRole("separator", { name: "Resize terminal" }),
      ).toBeVisible();
    });
  });

  test("spawns the backend-selected shell and kills it when closed", async () => {
    const spawnBodies: unknown[] = [];
    const killChatIds: (string | null)[] = [];
    server.use(
      http.post("*/v1/exec/spawn", async ({ request }) => {
        spawnBodies.push(await request.json());
        return HttpResponse.json({
          process_id: "spawned-1234",
          status: "running",
          command_preview: "powershell.exe",
        });
      }),
      http.post("*/v1/exec/spawned-1234/resize", () => HttpResponse.json({})),
      http.post("*/v1/exec/spawned-1234/kill", ({ request }) => {
        killChatIds.push(new URL(request.url).searchParams.get("chat_id"));
        return HttpResponse.json({
          process_id: "spawned-1234",
          status: "killed",
        });
      }),
    );

    const { user } = renderTerminalPanel();
    await user.click(
      await screen.findByRole("button", { name: "New terminal" }),
    );

    expect(
      await screen.findByRole("tab", { name: /powershell\.exe · spawned/i }),
    ).toBeVisible();
    expect(spawnBodies).toEqual([
      {
        chat_id: "chat-a",
        cwd: "/worktrees/chat-a",
        env: { TERM: "xterm-256color", COLORTERM: "truecolor", NO_COLOR: "" },
        pty: true,
        rows: 24,
        cols: 80,
      },
    ]);

    await user.click(
      screen.getByRole("button", { name: /Close powershell\.exe · spawned/i }),
    );
    await waitFor(() => expect(killChatIds).toEqual(["chat-a"]));
    expect(window.confirm).toHaveBeenCalled();
    await waitFor(() =>
      expect(
        screen.queryByRole("tab", { name: /powershell\.exe · spawned/i }),
      ).not.toBeInTheDocument(),
    );
  });

  test("uses the shell fallback when spawn preview is absent", async () => {
    server.use(
      http.post("*/v1/exec/spawn", () =>
        HttpResponse.json({ process_id: "fallback-1234", status: "running" }),
      ),
      http.post("*/v1/exec/fallback-1234/resize", () => HttpResponse.json({})),
    );

    const { user } = renderTerminalPanel();
    await user.click(
      await screen.findByRole("button", { name: "New terminal" }),
    );

    expect(
      await screen.findByRole("tab", { name: /shell · fallback/i }),
    ).toBeVisible();
  });

  test("shows an honest disabled state for a 403 spawn response", async () => {
    server.use(
      http.post("*/v1/exec/spawn", () =>
        HttpResponse.text("exec HTTP is disabled", { status: 403 }),
      ),
    );

    const { user } = renderTerminalPanel();
    await user.click(
      await screen.findByRole("button", { name: "New terminal" }),
    );

    const disabledTitle = await screen.findByText("Browser terminal disabled");
    expect(disabledTitle).toBeVisible();
    expect(screen.getByText(/REFACT_DISABLE_EXEC_HTTP policy/i)).toBeVisible();
  });

  test("hides old terminal state immediately after an engine change and ignores a late spawn", async () => {
    const row = execRow("same-id", { command_preview: "old-engine" });
    mockList(() => (bus.opens.length === 1 ? [row] : "unavailable"));
    let completeSpawn: (() => void) | undefined;
    server.use(
      http.post(
        "*/v1/exec/spawn",
        () =>
          new Promise<Response>((resolve) => {
            completeSpawn = () =>
              resolve(
                HttpResponse.json({
                  process_id: "late-spawn",
                  status: "running",
                }),
              );
          }),
      ),
    );
    const view = renderTerminalPanel();
    openWorkbench(view);
    expect(
      await screen.findByRole("tab", { name: /old-engine/ }),
    ).toBeVisible();
    await view.user.click(screen.getByRole("button", { name: "New terminal" }));
    await waitFor(() => expect(completeSpawn).toBeDefined());
    act(() => {
      view.store.dispatch(
        updateConfig({
          engineServed: false,
          lspUrl: "https://new-engine.example",
        }),
      );
    });
    expect(screen.queryByRole("tab", { name: /old-engine/ })).toBeNull();
    expect(
      await screen.findByText("Event bus topic unavailable"),
    ).toBeVisible();
    await act(async () => {
      completeSpawn?.();
      await Promise.resolve();
    });
    expect(selectTerminalSessions(view.store.getState(), "chat-a")).toEqual([]);
    expect(processInterests()).toEqual([]);
  });

  test("does not carry a list failure to another chat", async () => {
    mockList((chatId) => (chatId === "chat-a" ? "unavailable" : []));

    const view = renderTerminalPanel();
    openWorkbench(view);
    expect(
      await screen.findByText("Event bus topic unavailable"),
    ).toBeVisible();

    addChat(view, "chat-b");
    view.rerender(<TerminalPanel chatId="chat-b" />);
    openWorkbench(view, "chat-b");

    expect(await screen.findByText("No terminal sessions")).toBeVisible();
    expect(screen.queryByText("Event bus topic unavailable")).toBeNull();
    expect(listInterest("chat-b")).toBeDefined();
  });

  test("an explicit retry requests a new list checkpoint", async () => {
    mockList((_chatId, reset) => (reset ? [] : "unavailable"));
    const view = renderTerminalPanel();
    openWorkbench(view);
    await view.user.click(
      await screen.findByRole("button", { name: "Try again" }),
    );
    expect(await screen.findByText("No terminal sessions")).toBeVisible();
    expect(bus.controls.flatMap(({ reset }) => reset ?? [])).toEqual([
      listInterest("chat-a"),
    ]);
  });
});
