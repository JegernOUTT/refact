import { createElement } from "react";
import { http, HttpResponse } from "msw";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  browserEventBus,
  browserTestProjectId,
} from "../../__fixtures__/browserEventBus";
import { setUpStore, type AppStore } from "../../app/store";
import { tabsApi } from "../../services/refact/browserShell/tabs";
import { subscribeToBus } from "../../services/refact/eventBus/store";
import { server } from "../../utils/mockServer";
import {
  createDefaultChatState,
  render,
  waitFor,
} from "../../utils/test-utils";
import {
  browserStatusInterest,
  selectProjectBrowserStatus,
} from "../Browser/browserViews";
import {
  applyShellFixture,
  shellHistory,
  shellTab,
} from "../Browser/shell/testUtils";
import type { TabDisplayData } from "../Chat/Thread";
import type { OpenTask } from "../Tasks/tasksSlice";
import { makeGitDiffSurfaceKey } from "./surfaceKey";
import { displayInfoForSurface, useTabDisplay } from "./tabDisplay";
import { openTab, showBrowserTabForChat } from "./workspaceSlice";

async function publishStatus(store: AppStore, status: unknown) {
  store.dispatch(subscribeToBus(browserStatusInterest, () => undefined));
  browserEventBus(status).start(store);
  await waitFor(() =>
    expect(selectProjectBrowserStatus(store.getState())).toBeDefined(),
  );
}

describe("tab display details", () => {
  it("preserves genuine historical mode, badge and notification metadata", () => {
    const tab: TabDisplayData = {
      id: "history",
      title: "Full history title",
      mode: "task_planner",
      activity: "waiting_user",
      session_state: "waiting_user_input",
      is_buddy_chat: true,
      is_task_chat: true,
      unreadNotificationCount: 17,
    };
    expect(
      displayInfoForSurface(
        "chat:history",
        new Map([[tab.id, tab]]),
        {},
        new Map(),
      ),
    ).toMatchObject({
      ...tab,
      kind: "chat",
      tooltip: tab.title,
    });
  });

  it("retains full Windows file paths separately from their visible basename", () => {
    expect(
      displayInfoForSurface(
        "file:C:\\project\\long directory\\file.ts",
        new Map(),
        {},
        new Map(),
      ),
    ).toMatchObject({
      title: "file.ts",
      filePath: "C:\\project\\long directory\\file.ts",
      kind: "file",
    });
  });

  it("exposes existing planner mode and task identity without invented branch or project", () => {
    const task: OpenTask = {
      id: "task",
      name: "Full task title",
      activeChat: { type: "planner", chatId: "planner" },
      plannerChats: [
        {
          id: "planner",
          title: "Planner",
          createdAt: "",
          updatedAt: "",
          mode: "task_planner",
          sessionState: "generating",
        },
      ],
    };
    const display = displayInfoForSurface(
      "task:task",
      new Map([
        [
          "planner",
          {
            id: "planner",
            title: "Planner",
            mode: "task_planner",
            activity: "working",
            unreadNotificationCount: 3,
          },
        ],
      ]),
      {},
      new Map([[task.id, task]]),
    );
    expect(display).toMatchObject({
      title: task.name,
      kind: "task",
      taskId: "task",
      mode: "task_planner",
      session_state: "generating",
      unreadNotificationCount: 3,
    });
    expect(display.branch).toBeUndefined();
    expect(display.project).toBeUndefined();
  });

  it("exposes diff root, full file path and existing revision context", () => {
    const key = makeGitDiffSurfaceKey({
      root: "/repo",
      path: "src/file.ts",
      old_path: null,
      left: { rev: "HEAD", path: "src/file.ts" },
      right: { rev: "WORKTREE", path: "src/file.ts" },
      kind: "working",
    });
    expect(displayInfoForSurface(key, new Map(), {}, new Map())).toMatchObject({
      kind: "gitdiff",
      title: "file.ts",
      root: "/repo",
      filePath: "/repo/src/file.ts",
      context: "src/file.ts (HEAD ↔ Working tree)",
    });
  });
});

describe("browser tab display", () => {
  it("carries the browser tab's state into the display", () => {
    const display = displayInfoForSurface(
      "browser:t1",
      new Map(),
      {},
      new Map(),
      new Map([
        [
          "t1",
          {
            title: "Docs",
            url: "https://docs.test/a",
            faviconUrl: "blob:icon",
            busy: true,
            agentActive: true,
            agentTab: true,
            privateTab: true,
            crashed: true,
            ownerChat: "Research chat",
            agentStep: "click: Submit",
          },
        ],
      ]),
    );
    expect(display).toMatchObject({
      kind: "browser",
      title: "Docs",
      url: "https://docs.test/a",
      faviconUrl: "blob:icon",
      busy: true,
      agentActive: true,
      agentTab: true,
      privateTab: true,
      crashed: true,
      ownerChat: "Research chat",
      agentStep: "click: Submit",
    });
  });

  it("shows invisible characters of page titles and URLs as markers", () => {
    const display = displayInfoForSurface(
      "browser:t1",
      new Map(),
      {},
      new Map(),
      new Map([
        ["t1", { title: "pay\u202Eexe.pdf", url: "https://x.test/\u200Bp" }],
      ]),
    );
    expect(display.title).toBe("pay⟨U+202E⟩exe.pdf");
    expect(display.url).toBe("https://x.test/⟨U+200B⟩p");
    expect(display.tooltip).toBe("https://x.test/⟨U+200B⟩p");
  });

  it("resolves favicons and live tab state from the shell events", async () => {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const store = setUpStore({ chat });
    store.dispatch(openTab(`chat:${chatId}`));
    store.dispatch(showBrowserTabForChat({ chatId, tabId: "t1" }));
    store.dispatch(showBrowserTabForChat({ chatId, tabId: "t2" }));
    const statusTab = (tabId: string, lastUsed: number) => ({
      tab_id: tabId,
      url: `https://example.test/${tabId}`,
      title: tabId,
      active: false,
      name: null,
      opened_by_chat: chatId,
      last_chat: chatId,
      last_used_ms: lastUsed,
    });
    server.use(
      http.get(
        "*/v1/browser/project/favicon",
        () =>
          new HttpResponse(new Uint8Array([1, 2, 3]), {
            headers: { "Content-Type": "image/png" },
          }),
      ),
    );
    await publishStatus(store, {
      project_id: browserTestProjectId,
      running: true,
      connected: true,
      runtime_id: "runtime-a",
      active_tab: null,
      tabs: [statusTab("t1", 5), statusTab("t2", 9)],
    });
    applyShellFixture(
      store,
      shellHistory("runtime-a").snapshot([
        shellTab("t1", {
          title: "Shop",
          favicon_rev: 2,
          loading: true,
          agent_access: "user_only",
          agent: {
            chat_id: chatId,
            root_chat_id: null,
            batch_id: "b1",
            since_ms: 1,
            step: { index: 3, action: "click", summary: "Add to cart" },
          },
        }),
        shellTab("t2", { title: "Docs", crashed: true }),
      ]),
    );
    let resolve: ReturnType<typeof useTabDisplay> = () => {
      throw new Error("not rendered");
    };
    const Probe = () => {
      resolve = useTabDisplay();
      return null;
    };
    render(createElement(Probe), { store });
    await waitFor(() =>
      expect(resolve("browser:t1").faviconUrl).toMatch(/^blob:/),
    );
    expect(resolve("browser:t1")).toMatchObject({
      title: "Shop",
      busy: true,
      agentActive: true,
      privateTab: true,
      crashed: false,
      agentStep: "Step 3 · click: Add to cart",
    });
    expect(resolve("browser:t1").agentTab).toBeFalsy();
    expect(resolve("browser:t2")).toMatchObject({
      title: "Docs",
      crashed: true,
      busy: false,
      agentActive: false,
      agentTab: true,
      privateTab: false,
    });
    expect(resolve("browser:t2").faviconUrl).toBeUndefined();
  });
});

describe("favicon object URLs", () => {
  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  const request = { runtime_id: "runtime-a", tab_id: "t1", rev: 2 };

  async function faviconStore(
    respond: (call: number) => Promise<Response> | Response,
  ) {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const store = setUpStore({ chat });
    store.dispatch(openTab(`chat:${chatId}`));
    store.dispatch(showBrowserTabForChat({ chatId, tabId: "t1" }));
    let calls = 0;
    server.use(
      http.get("*/v1/browser/project/favicon", () => respond(++calls)),
    );
    await publishStatus(store, {
      project_id: browserTestProjectId,
      running: true,
      connected: true,
      runtime_id: "runtime-a",
      active_tab: null,
      tabs: [
        {
          tab_id: "t1",
          url: "https://example.test/t1",
          title: "t1",
          active: false,
          name: null,
          opened_by_chat: chatId,
          last_chat: chatId,
          last_used_ms: null,
        },
      ],
    });
    applyShellFixture(
      store,
      shellHistory("runtime-a").snapshot([
        shellTab("t1", { title: "Shop", favicon_rev: 2 }),
      ]),
    );
    let resolve: ReturnType<typeof useTabDisplay> = () => {
      throw new Error("not rendered");
    };
    const Probe = () => {
      resolve = useTabDisplay();
      return null;
    };
    const view = render(createElement(Probe), { store });
    return { store, view, favicon: () => resolve("browser:t1").faviconUrl };
  }

  const png = (byte: number) =>
    new HttpResponse(new Uint8Array([137, 80, byte]), {
      headers: { "Content-Type": "image/png" },
    });

  it("revokes the shown URL when the favicon is refetched and when it is no longer shown", async () => {
    const create = vi.spyOn(URL, "createObjectURL");
    const revoke = vi.spyOn(URL, "revokeObjectURL");
    const { store, view, favicon } = await faviconStore((call) => png(call));
    await waitFor(() => expect(favicon()).toMatch(/^blob:/));
    const first = favicon();
    await store
      .dispatch(
        tabsApi.endpoints.browserFavicon.initiate(request, {
          forceRefetch: true,
          subscribe: false,
        }),
      )
      .unwrap();
    await waitFor(() => expect(favicon()).not.toBe(first));
    expect(favicon()).toMatch(/^blob:/);
    expect(revoke).toHaveBeenCalledWith(first);
    view.unmount();
    vi.useFakeTimers();
    await vi.advanceTimersByTimeAsync(11_000);
    const created = create.mock.results.map((result): unknown => result.value);
    expect(created).toHaveLength(2);
    for (const url of created) expect(revoke).toHaveBeenCalledWith(url);
  });

  it("makes no URL for a favicon that arrives after its entry was dropped", async () => {
    const create = vi.spyOn(URL, "createObjectURL");
    let release: () => void = () => undefined;
    const gate = new Promise<void>((resolve) => {
      release = resolve;
    });
    let answered = false;
    const { store, view } = await faviconStore(async () => {
      await gate;
      answered = true;
      return png(1);
    });
    await waitFor(() =>
      expect(
        tabsApi.endpoints.browserFavicon.select(request)(store.getState())
          .isLoading,
      ).toBe(true),
    );
    view.unmount();
    store.dispatch(tabsApi.util.resetApiState());
    release();
    await waitFor(() => expect(answered).toBe(true));
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(create).not.toHaveBeenCalled();
  });
});
