import { http, HttpResponse } from "msw";
import { act } from "react-dom/test-utils";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";

import { render, screen, waitFor } from "../../utils/test-utils";
import { chatModesSnapshot, server } from "../../utils/mockServer";
import { Toolbar, type Tab } from "./Toolbar";
import {
  applyChatEvent,
  createChatWithId,
  switchToThread,
} from "../../features/Chat/Thread";
import { isLocalDraftChatId } from "../../features/Chat/Thread/draftSettings";
import { push } from "../../features/Pages/pagesSlice";
import {
  createWorkspace,
  selectActiveWorkspaceId,
  selectWorkspaceZoom,
} from "../../features/Workspace/namedWorkspaces";
import { provideSessionPermissions } from "../../features/Auth/AuthGate/authPermissions";
import { openTask } from "../../features/Tasks";
import {
  makeSurfaceKey,
  openTab,
  setActiveTab,
  selectFocusedWorkspaceSurfaceKey,
} from "../../features/Workspace";
import type { TaskMeta } from "../../services/refact/tasks";

const baseConfig = {
  host: "web" as const,
  lspPort: 8001,
  lspUrl: "http://127.0.0.1:8001/v1/ping/Refact",
  themeProps: { appearance: "dark" as const },
};

function recordChatCreationRequests() {
  const requests = vi.fn<(path: string) => void>();
  const record = ({ request }: { request: Request }) => {
    requests(new URL(request.url).pathname);
    return HttpResponse.json({}, { status: 500 });
  };
  server.use(
    http.post("*/v1/chats", record),
    http.post("*/v1/chats/:id/commands", record),
  );
  return requests;
}

const chatModesResponse = {
  modes: [
    {
      id: "agent",
      title: "Agent",
      description: "Agent mode",
      tools_count: 1,
      thread_defaults: {
        include_project_info: true,
        auto_approve_editing_tools: false,
        auto_approve_dangerous_commands: false,
      },
      ui: { order: 1, tags: [] },
    },
  ],
  errors: [],
};

const createdTask: TaskMeta = {
  id: "task-new",
  name: "New Task",
  status: "planning",
  created_at: "2026-06-07T00:00:00.000Z",
  updated_at: "2026-06-07T00:00:00.000Z",
  cards_total: 0,
  cards_done: 0,
  cards_failed: 0,
  agents_active: 0,
};

function useToolbarHandlers(tasks: TaskMeta[] = []) {
  server.use(
    http.get("*/v1/tasks", () => HttpResponse.json(tasks)),
    http.post("*/v1/tasks", () => HttpResponse.json(createdTask)),
    chatModesSnapshot(chatModesResponse),
    http.post("*/v1/chats/:id/commands", () =>
      HttpResponse.json({ status: "queued" }),
    ),
  );
}

function pagesForActiveTab(activeTab: Tab) {
  if (activeTab.type === "dashboard") return [{ name: "history" as const }];
  if (activeTab.type === "task") {
    return [
      { name: "history" as const },
      { name: "task workspace" as const, taskId: activeTab.taskId },
    ];
  }
  if (activeTab.type === "buddy") {
    return [{ name: "history" as const }, { name: "buddy" as const }];
  }
  return [{ name: "history" as const }, { name: "chat" as const }];
}

function renderToolbar(activeTab: Tab) {
  return render(<Toolbar activeTab={activeTab} />, {
    preloadedState: {
      config: baseConfig,
      pages: pagesForActiveTab(activeTab),
    },
  });
}

function rerenderToolbar(
  view: ReturnType<typeof renderToolbar>,
  activeTab: Tab,
) {
  view.rerender(<Toolbar activeTab={activeTab} />);
}

function arrangeFocusedWorkspaceChatWithHiddenCurrent(
  view: ReturnType<typeof renderToolbar>,
  focusedId = "chat-focused",
  hiddenId = "chat-hidden",
) {
  const focusedSurface = makeSurfaceKey("chat", focusedId);

  act(() => {
    view.store.dispatch(createChatWithId({ id: focusedId, title: "Focused" }));
    view.store.dispatch(openTab(focusedSurface));
    view.store.dispatch(setActiveTab(focusedSurface));
    view.store.dispatch(
      createChatWithId({ id: hiddenId, title: "Hidden", openTab: false }),
    );
    view.store.dispatch(switchToThread({ id: hiddenId, openTab: false }));
  });
}

async function expectNewChatCleansFocusedWorkspaceChat(
  view: ReturnType<typeof renderToolbar>,
  focusedId = "chat-focused",
  hiddenId = "chat-hidden",
) {
  await view.user.click(screen.getByRole("button", { name: "New Chat" }));

  await waitFor(() => {
    expect(view.store.getState().chat.current_thread_id).not.toBe(hiddenId);
  });
  expect(view.store.getState().chat.threads[focusedId]).toBeUndefined();
  expect(view.store.getState().chat.threads[hiddenId]).toBeDefined();
  expect(view.store.getState().pages.at(-1)?.name).toBe("chat");
}

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("Dropdown navigation", () => {
  it("removes the open daemon shortcut immediately on loss of project settings access", async () => {
    useToolbarHandlers();
    const toolbar = (role: "admin" | "user") =>
      provideSessionPermissions(
        {
          mode: "on",
          caller: {
            kind: "account",
            account: { id: "a", username: "Pat", role },
          },
        },
        <Toolbar activeTab={{ type: "dashboard" }} />,
      );
    const { user, rerender } = render(toolbar("admin"), {
      preloadedState: { config: baseConfig },
    });
    await user.click(screen.getByRole("button", { name: "Engine status" }));
    expect(
      await screen.findByRole("button", { name: "Refact Daemon" }),
    ).toBeVisible();
    rerender(toolbar("user"));
    expect(screen.queryByRole("button", { name: "Engine status" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Refact Daemon" })).toBeNull();
    expect(screen.getByRole("button", { name: "New Chat" })).toBeVisible();
  });

  it("clicking Settings dispatches push({name:'general settings'})", async () => {
    useToolbarHandlers();
    const { store } = renderToolbar({ type: "dashboard" });

    await userEvent.click(screen.getByRole("button", { name: "Menu" }));
    await userEvent.click(
      await screen.findByRole("menuitem", { name: "Settings" }),
    );

    expect(store.getState().pages.at(-1)?.name).toBe("general settings");
  });

  it("clicking Performance opens the performance page", async () => {
    useToolbarHandlers();
    const { store } = renderToolbar({ type: "dashboard" });

    await userEvent.click(screen.getByRole("button", { name: "Menu" }));
    await userEvent.click(
      await screen.findByRole("menuitem", { name: "Performance" }),
    );

    expect(store.getState().pages.at(-1)?.name).toBe("performance");
  });

  it("clicking Extension Settings sends openSettings postMessage on an IDE host", async () => {
    useToolbarHandlers();
    const postMessageSpy = vi.spyOn(window, "postMessage");

    render(<Toolbar activeTab={{ type: "dashboard" }} />, {
      preloadedState: {
        config: { ...baseConfig, host: "vscode" as const },
        pages: pagesForActiveTab({ type: "dashboard" }),
      },
    });

    await userEvent.click(screen.getByRole("button", { name: "Menu" }));
    await userEvent.click(
      await screen.findByRole("menuitem", { name: "Extension Settings" }),
    );

    expect(postMessageSpy).toHaveBeenCalledWith(
      expect.objectContaining({ type: "ide/openSettings" }),
      "*",
    );
  });

  it("hides IDE-only menu items on the web host", async () => {
    useToolbarHandlers();
    renderToolbar({ type: "dashboard" });

    await userEvent.click(screen.getByRole("button", { name: "Menu" }));
    await screen.findByRole("menuitem", { name: "Settings" });

    expect(
      screen.queryByRole("menuitem", { name: "Extension Settings" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("menuitem", { name: "Plugin Settings" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("menuitem", { name: "Edit privacy.yaml" }),
    ).not.toBeInTheDocument();
  });
});

describe("Toolbar pane-only workspace navigation", () => {
  it("keeps a draft that gained a message after the toolbar mounted", async () => {
    useToolbarHandlers();
    const id = "chat-late-message";
    const view = renderToolbar({ type: "chat", id });
    act(() => {
      view.store.dispatch(createChatWithId({ id, title: "Draft" }));
      view.store.dispatch(
        applyChatEvent({
          type: "message_added",
          chat_id: id,
          seq: "1",
          index: 0,
          message: { role: "user", message_id: "m", content: "Keep this chat" },
        }),
      );
    });
    await view.user.click(screen.getByRole("button", { name: "New Chat" }));
    const { chat } = view.store.getState();
    expect(chat.current_thread_id).not.toBe(id);
    expect(chat.threads[id]?.thread.messages[0]?.content).toBe(
      "Keep this chat",
    );
  });

  it("leaves Home navigation exclusively to the activity rail", () => {
    useToolbarHandlers();
    renderToolbar({ type: "chat", id: "chat-1" });

    expect(
      screen.queryByRole("button", { name: "Home" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Workspace panels" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Live edits" }),
    ).not.toBeInTheDocument();
  });

  it("opens the engine status popover with the Engine URL link and Daemon action", async () => {
    useToolbarHandlers();
    window.__REFACT_ENGINE_ORIGIN_CANDIDATES__ = [];
    const view = renderToolbar({ type: "dashboard" });

    await view.user.click(
      screen.getByRole("button", { name: "Engine status" }),
    );

    expect(
      await screen.findByRole("link", {
        name: "Engine URL http://127.0.0.1:8001",
      }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Refact Daemon" }),
    ).toBeInTheDocument();
  });

  it("opens a server-created Review without sending mode settings or a message", async () => {
    useToolbarHandlers();
    const engineRequests = recordChatCreationRequests();
    const reviewRequest =
      vi.fn<(body: { client_request_id: string }) => void>();
    const reviewChatId = "00000000-0000-4000-8000-000000000123";
    server.use(
      http.post("*/v1/review-chats", async ({ request }) => {
        const body = (await request.json()) as { client_request_id: string };
        reviewRequest(body);
        return HttpResponse.json({
          status: "created",
          chat_id: reviewChatId,
          settings_revision: "1",
          client_request_id: body.client_request_id,
        });
      }),
    );
    const view = renderToolbar({ type: "dashboard" });
    arrangeFocusedWorkspaceChatWithHiddenCurrent(view);
    rerenderToolbar(view, { type: "dashboard" });
    const initialIds = new Set(Object.keys(view.store.getState().chat.threads));
    const observedModes: (string | undefined)[] = [];
    const unsubscribe = view.store.subscribe(() => {
      const { chat } = view.store.getState();
      if (chat.current_thread_id && !initialIds.has(chat.current_thread_id)) {
        observedModes.push(chat.threads[chat.current_thread_id]?.thread.mode);
      }
    });

    await view.user.click(
      screen.getByRole("button", { name: "More new actions" }),
    );
    const retiredActions = /handoff|switch mode|restart mode/i;
    expect(screen.queryByRole("button", { name: retiredActions })).toBeNull();
    expect(screen.queryByRole("menuitem", { name: retiredActions })).toBeNull();
    await view.user.click(
      await screen.findByRole("menuitem", { name: "New Review" }),
    );
    await waitFor(() =>
      expect(view.store.getState().chat.current_thread_id).toBe(reviewChatId),
    );
    unsubscribe();

    const state = view.store.getState();
    const reviewId = state.chat.current_thread_id;
    expect(initialIds.has(reviewId)).toBe(false);
    expect(state.chat.threads[reviewId]?.thread.mode).toBe("review");
    expect(observedModes.length).toBeGreaterThan(0);
    expect(observedModes.every((mode) => mode === "review")).toBe(true);
    expect(state.chat.threads["chat-focused"]).toBeUndefined();
    expect(state.chat.threads["chat-hidden"]).toBeDefined();
    expect(state.chat.open_thread_ids).toContain(reviewId);
    expect(selectFocusedWorkspaceSurfaceKey(state)).toBe(
      makeSurfaceKey("chat", reviewId),
    );
    expect(state.pages.at(-1)).toEqual({ name: "chat" });
    expect(isLocalDraftChatId(reviewId)).toBe(false);
    expect(reviewRequest).toHaveBeenCalledTimes(1);
    const [[body]] = reviewRequest.mock.calls;
    expect(Object.keys(body)).toEqual(["client_request_id"]);
    expect(typeof body.client_request_id).toBe("string");
    expect(engineRequests).not.toHaveBeenCalled();
  });

  it("creates a New Task from the split button menu and opens the task workspace", async () => {
    useToolbarHandlers();
    const view = renderToolbar({ type: "dashboard" });

    expect(
      screen.queryByRole("button", { name: "New Task" }),
    ).not.toBeInTheDocument();

    await view.user.click(
      screen.getByRole("button", { name: "More new actions" }),
    );
    await view.user.click(
      await screen.findByRole("menuitem", { name: "New Task" }),
    );

    await waitFor(() => {
      expect(view.store.getState().tasksUI.openTasks).toEqual(
        expect.arrayContaining([
          expect.objectContaining({ id: "task-new", name: "New Task" }),
        ]),
      );
      expect(view.store.getState().pages.at(-1)).toEqual({
        name: "task workspace",
        taskId: "task-new",
      });
    });
  });

  it("keeps chat and task navigation in the top rich tab row", async () => {
    useToolbarHandlers();
    const activeTab = { type: "chat" as const, id: "chat-a" };
    const view = renderToolbar(activeTab);
    const chatA = makeSurfaceKey("chat", "chat-a");

    act(() => {
      view.store.dispatch(
        createChatWithId({ id: "chat-a", title: "Chat Alpha" }),
      );
      view.store.dispatch(openTab(chatA));
      view.store.dispatch(setActiveTab(chatA));
      view.store.dispatch(openTask({ id: "task-a", name: "Task Alpha" }));
    });
    rerenderToolbar(view, activeTab);

    expect(
      screen.getByRole("tablist", { name: "Workspace tabs" }),
    ).toBeInTheDocument();
    expect(screen.getByRole("tab", { name: /Chat Alpha/ })).toBeInTheDocument();
    await view.user.click(screen.getByRole("tab", { name: /Task Alpha/ }));
    expect(view.store.getState().pages.at(-1)).toEqual({ name: "chat" });
    expect(selectFocusedWorkspaceSurfaceKey(view.store.getState())).toBe(
      makeSurfaceKey("task", "task-a"),
    );
    expect(view.store.getState().workspace.activeTabId).toBe(chatA);

    act(() => {
      view.store.dispatch(push({ name: "task workspace", taskId: "task-a" }));
    });
    rerenderToolbar(view, {
      type: "task",
      taskId: "task-a",
      taskName: "Task Alpha",
    });

    expect(
      screen.getByRole("tablist", { name: "Workspace tabs" }),
    ).toBeInTheDocument();
    await view.user.click(screen.getByRole("tab", { name: /Chat Alpha/ }));
    expect(view.store.getState().pages.at(-1)).toEqual({ name: "chat" });
    expect(view.store.getState().workspace.activeTabId).toBe(chatA);
    expect(selectFocusedWorkspaceSurfaceKey(view.store.getState())).toBe(chatA);
  });

  it("hides chat and task tabs on Home without closing the layout", async () => {
    useToolbarHandlers();
    const view = renderToolbar({ type: "dashboard" });
    const chatA = makeSurfaceKey("chat", "chat-a");

    act(() => {
      view.store.dispatch(
        createChatWithId({ id: "chat-a", title: "Chat Alpha" }),
      );
      view.store.dispatch(openTab(chatA));
      view.store.dispatch(setActiveTab(chatA));
      view.store.dispatch(openTask({ id: "task-a", name: "Task Alpha" }));
    });
    rerenderToolbar(view, { type: "dashboard" });

    expect(screen.queryByRole("tablist")).not.toBeInTheDocument();
    expect(screen.queryByRole("tab")).not.toBeInTheDocument();
    expect(view.store.getState().workspace.tabs).toContain(chatA);
    expect(view.store.getState().tasksUI.openTasks).toContainEqual(
      expect.objectContaining({ id: "task-a" }),
    );
    await view.user.keyboard("{Escape}");
    expect(
      screen.queryByRole("button", { name: "Home" }),
    ).not.toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "New Chat" }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "More new actions" }),
    ).toBeInTheDocument();
  });

  it("creates a chat in Default from Home, not the last selected layout", async () => {
    useToolbarHandlers();
    const view = renderToolbar({ type: "dashboard" });
    act(() => {
      view.store.dispatch(createWorkspace({ name: "Other" }));
    });
    expect(selectActiveWorkspaceId(view.store.getState())).not.toBe("default");
    await view.user.click(screen.getByRole("button", { name: "New Chat" }));
    const state = view.store.getState();
    expect(selectActiveWorkspaceId(state)).toBe("default");
    expect(selectFocusedWorkspaceSurfaceKey(state)).toBe(
      `chat:${state.chat.current_thread_id}`,
    );
    expect(state.pages.at(-1)).toEqual({ name: "chat" });
  });

  it("hides tabs in chat zoom and keeps Restore layout accessible", async () => {
    useToolbarHandlers();
    const { store, user } = renderToolbar({ type: "chat", id: "zoom" });
    act(() => {
      store.dispatch(createChatWithId({ id: "zoom", title: "Zoom test" }));
      store.dispatch(openTab("chat:zoom"));
      store.dispatch(setActiveTab("chat:zoom"));
    });
    expect(screen.getByRole("tablist")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Zoom chat" }));
    expect(selectWorkspaceZoom(store.getState())).toBe("chat:zoom");
    expect(screen.queryByRole("tablist")).toBeNull();
    await user.click(screen.getByRole("button", { name: "Restore layout" }));
    expect(selectWorkspaceZoom(store.getState())).toBeNull();
    expect(screen.getByRole("tablist")).toBeInTheDocument();
  });

  it("keeps the empty dashboard free of tabs and legacy panel launchers", () => {
    useToolbarHandlers();
    renderToolbar({ type: "dashboard" });

    expect(screen.queryByRole("tab")).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Open workspace panel" }),
    ).not.toBeInTheDocument();
  });

  it("opens the Daemon page from the engine status popover", async () => {
    useToolbarHandlers();
    const view = renderToolbar({ type: "dashboard" });

    await view.user.click(
      screen.getByRole("button", { name: "Engine status" }),
    );
    await view.user.click(
      await screen.findByRole("button", { name: "Refact Daemon" }),
    );

    expect(view.store.getState().pages.at(-1)).toEqual({
      name: "refact daemon",
    });
  });

  it("keeps New Chat, New Task, theme, and menu actions functional", async () => {
    useToolbarHandlers();
    const engineRequests = recordChatCreationRequests();
    const activeTab = { type: "chat" as const, id: "chat-a" };
    const view = renderToolbar(activeTab);
    const initialThreadId = view.store.getState().chat.current_thread_id;

    expect(
      screen.queryByRole("button", { name: "Home" }),
    ).not.toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "New Chat" }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "More new actions" }),
    ).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Menu" })).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Toggle Dark Mode" }),
    ).not.toBeInTheDocument();

    await view.user.click(screen.getByRole("button", { name: "New Chat" }));
    expect(view.store.getState().chat.current_thread_id).not.toBe(
      initialThreadId,
    );
    expect(view.store.getState().pages.at(-1)?.name).toBe("chat");

    const newChatId = view.store.getState().chat.current_thread_id;
    expect(isLocalDraftChatId(newChatId)).toBe(true);
    expect(
      view.store.getState().chat.threads[newChatId]?.draft_settings?.seed,
    ).toEqual({});
    expect(engineRequests).not.toHaveBeenCalled();

    await view.user.click(screen.getByRole("button", { name: "Menu" }));
    await view.user.click(
      await screen.findByRole("menuitem", { name: "Toggle Dark Mode" }),
    );
    expect(view.store.getState().config.themeProps.appearance).toBe("light");
    expect(engineRequests).not.toHaveBeenCalled();
  });

  it("hides the theme toggle menu item on IDE hosts", async () => {
    useToolbarHandlers();
    render(<Toolbar activeTab={{ type: "dashboard" }} />, {
      preloadedState: {
        config: { ...baseConfig, host: "vscode" as const },
        pages: pagesForActiveTab({ type: "dashboard" }),
      },
    });

    await userEvent.click(screen.getByRole("button", { name: "Menu" }));
    await screen.findByRole("menuitem", { name: "Settings" });

    expect(
      screen.queryByRole("menuitem", { name: "Toggle Dark Mode" }),
    ).not.toBeInTheDocument();
  });

  it("uses the active workspace chat for New Chat cleanup", async () => {
    useToolbarHandlers();
    const activeTab = { type: "chat" as const, id: "chat-visible" };
    const view = renderToolbar(activeTab);

    act(() => {
      view.store.dispatch(
        createChatWithId({ id: "chat-visible", title: "Visible Chat" }),
      );
      view.store.dispatch(
        createChatWithId({
          id: "task-hidden",
          title: "Task Hidden",
          openTab: false,
        }),
      );
      view.store.dispatch(
        switchToThread({ id: "task-hidden", openTab: false }),
      );
    });
    rerenderToolbar(view, activeTab);

    await view.user.click(screen.getByRole("button", { name: "New Chat" }));

    await waitFor(() => {
      expect(view.store.getState().chat.current_thread_id).not.toBe(
        "task-hidden",
      );
    });
    expect(view.store.getState().chat.threads["chat-visible"]).toBeUndefined();
    expect(view.store.getState().chat.threads["task-hidden"]).toBeDefined();
    expect(view.store.getState().chat.open_thread_ids).not.toContain(
      "task-hidden",
    );
    expect(view.store.getState().chat.open_thread_ids).toContain(
      view.store.getState().chat.current_thread_id,
    );
    expect(view.store.getState().chat.current_thread_id).not.toBe(
      "chat-visible",
    );
  });

  it("uses the focused workspace chat for New Chat cleanup from dashboard", async () => {
    useToolbarHandlers();
    const view = renderToolbar({ type: "dashboard" });
    arrangeFocusedWorkspaceChatWithHiddenCurrent(view);
    rerenderToolbar(view, { type: "dashboard" });

    await expectNewChatCleansFocusedWorkspaceChat(view);
  });

  it("does not clean a hidden current chat from dashboard without focused workspace chat", async () => {
    useToolbarHandlers();
    const view = renderToolbar({ type: "dashboard" });

    act(() => {
      view.store.dispatch(
        createChatWithId({
          id: "chat-hidden",
          title: "Hidden",
          openTab: false,
        }),
      );
      view.store.dispatch(
        switchToThread({ id: "chat-hidden", openTab: false }),
      );
    });
    rerenderToolbar(view, { type: "dashboard" });

    await view.user.click(screen.getByRole("button", { name: "New Chat" }));

    expect(view.store.getState().chat.threads["chat-hidden"]).toBeDefined();
    expect(view.store.getState().pages.at(-1)?.name).toBe("chat");
  });

  it("uses the focused workspace chat for New Chat cleanup from task workspace", async () => {
    useToolbarHandlers();
    const activeTab = {
      type: "task" as const,
      taskId: "task-a",
      taskName: "Task Alpha",
    };
    const view = renderToolbar(activeTab);
    arrangeFocusedWorkspaceChatWithHiddenCurrent(view);
    rerenderToolbar(view, activeTab);

    await expectNewChatCleansFocusedWorkspaceChat(view);
  });

  it("uses the focused workspace chat for New Chat cleanup from buddy", async () => {
    useToolbarHandlers();
    const activeTab = { type: "buddy" as const };
    const view = renderToolbar(activeTab);
    arrangeFocusedWorkspaceChatWithHiddenCurrent(view);
    rerenderToolbar(view, activeTab);

    await expectNewChatCleansFocusedWorkspaceChat(view);
  });
});
