import { http, HttpResponse } from "msw";
import { describe, expect, it, vi } from "vitest";
import {
  browserEventBus,
  browserStatusKey,
  browserTestProjectId,
} from "../../__fixtures__/browserEventBus";
import { subscribeToBus } from "../../services/refact/eventBus/store";
import { setUpStore } from "../../app/store";
import { browserApi } from "../../services/refact/browser";
import { server } from "../../utils/mockServer";
import { createDefaultChatState } from "../../utils/test-utils";
import {
  createWorkspace,
  switchWorkspace,
  DEFAULT_WORKSPACE_ID,
} from "../Workspace/namedWorkspaces";
import { displayInfoForSurface } from "../Workspace/tabDisplay";
import {
  openTab,
  selectBrowserViewOwners,
  showBrowserTabForChat,
} from "../Workspace/workspaceSlice";
import {
  browserTabTitle,
  browserUrlLabel,
  mostRecentChatTab,
} from "./browserTabTitle";
import {
  browserTabCloseStarted,
  openBrowserTabForChat,
  selectProjectBrowserStatus,
} from "./browserViews";
import { applyChatEvent } from "../Chat/Thread/actions";
import { findLeafByTab } from "../ChatPanes/panesTree";
import { closeTab } from "../Workspace/workspaceSlice";
import { selectBrowserAgentRecentlyActive } from "./browserViews";
import { followAgentPaused, followAgentSet } from "./shell/browserShellSlice";
import { applyShellFixture, shellHistory, shellTab } from "./shell/testUtils";

const tab = (tabId: string, fields: Record<string, unknown> = {}) => ({
  tab_id: tabId,
  url: "about:blank",
  title: "",
  active: false,
  name: null,
  opened_by_chat: null,
  last_chat: null,
  last_used_ms: null,
  ...fields,
});

describe("browser tab titles", () => {
  it("prefers the tool name, then the page title, then host and path", () => {
    expect(
      browserTabTitle({
        name: "Docs",
        title: "Guide",
        url: "https://docs.test/guide",
      }),
    ).toBe("Docs");
    expect(
      browserTabTitle({ name: " ", title: "Guide", url: "https://x.test/" }),
    ).toBe("Guide");
    expect(
      browserTabTitle({ name: null, title: "", url: "https://x.test/a/b?q=1" }),
    ).toBe("x.test/a/b");
    expect(browserTabTitle({ url: "about:blank" })).toBe("New tab");
    expect(browserTabTitle(undefined)).toBe("Browser tab");
    expect(browserUrlLabel(`https://x.test/${"a".repeat(80)}`)).toHaveLength(
      48,
    );
  });

  it.each(["about:blank", "", undefined])(
    "uses New tab rather than Chrome's about:blank title for URL %s",
    (url) => {
      expect(browserTabTitle({ title: " about:blank ", url })).toBe("New tab");
    },
  );

  it("preserves explicit names and real page titles even on blank tabs", () => {
    expect(
      browserTabTitle({
        name: "Research",
        title: "about:blank",
        url: "about:blank",
      }),
    ).toBe("Research");
    expect(browserTabTitle({ title: "Draft", url: "about:blank" })).toBe(
      "Draft",
    );
    expect(
      browserTabTitle({ title: "about:blank", url: "https://example.test/" }),
    ).toBe("about:blank");
  });

  it("titles browser tab surfaces from the tab metadata", () => {
    expect(
      displayInfoForSurface(
        "browser:tab-1",
        new Map(),
        {},
        new Map(),
        new Map([["tab-1", { title: "", url: "https://x.test/page" }]]),
      ),
    ).toMatchObject({ title: "x.test/page", kind: "browser" });
    expect(
      displayInfoForSurface("browser:tab-1", new Map(), {}, new Map()),
    ).toMatchObject({ title: "Browser tab", kind: "browser" });
  });

  it("picks the chat's own tab by last use, like the engine", () => {
    expect(
      mostRecentChatTab(
        [
          tab("old", { last_chat: "c", last_used_ms: 1 }),
          tab("recent", { last_chat: "c", last_used_ms: 3 }),
          tab("opened", { opened_by_chat: "c", last_used_ms: 5 }),
          tab("other", { last_chat: "d", last_used_ms: 9 }),
        ],
        "c",
      )?.tab_id,
    ).toBe("recent");
    expect(
      mostRecentChatTab(
        [
          tab("opened", { opened_by_chat: "c", last_used_ms: 5 }),
          tab("other", { last_chat: "d", last_used_ms: 9 }),
        ],
        "c",
      ),
    ).toBeUndefined();
    expect(mostRecentChatTab([tab("other")], "c")).toBeUndefined();
  });

  it("gives a tab opened by A and then used by B to B", () => {
    const tabs = [
      tab("b-own", { opened_by_chat: "b", last_chat: "b", last_used_ms: 1 }),
      tab("shared", { opened_by_chat: "a", last_chat: "b", last_used_ms: 7 }),
      tab("b-opened", { opened_by_chat: "b", last_used_ms: 9 }),
    ];
    expect(mostRecentChatTab(tabs, "b")?.tab_id).toBe("shared");
    expect(mostRecentChatTab(tabs, "a")).toBeUndefined();
  });
});

describe("browser workspace middleware", () => {
  it("prunes a view only after its tab is missing from two live statuses", async () => {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const store = setUpStore({ chat });
    store.dispatch(openTab(`chat:${chatId}`));
    store.dispatch(showBrowserTabForChat({ chatId, tabId: "gone" }));
    const missing = {
      running: true,
      connected: true,
      runtime_id: "r",
      tabs: [tab("other")],
    };
    const bus = browserEventBus(missing);
    const first = vi.fn();
    store.dispatch(subscribeToBus({ topic: "browser.status" }, first));
    bus.start(store);
    await vi.waitFor(() => expect(first).toHaveBeenCalledTimes(1));
    expect(selectBrowserViewOwners(store.getState())).toEqual({
      gone: chatId,
    });
    bus.snapshot(browserStatusKey, missing);
    await vi.waitFor(() =>
      expect(selectBrowserViewOwners(store.getState())).toEqual({}),
    );
  });

  it("keeps a live hidden view while pruning a stale view from the active workspace", async () => {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const store = setUpStore({ chat });
    store.dispatch(openTab(`chat:${chatId}`));
    store.dispatch(showBrowserTabForChat({ chatId, tabId: "hidden" }));
    store.dispatch(createWorkspace({ name: "Copy", copy: true }));
    store.dispatch(closeTab("browser:hidden"));
    store.dispatch(showBrowserTabForChat({ chatId, tabId: "gone" }));
    const status = {
      running: true,
      connected: true,
      runtime_id: "r",
      tabs: [tab("hidden")],
    };
    const bus = browserEventBus(status);
    const first = vi.fn();
    store.dispatch(subscribeToBus({ topic: "browser.status" }, first));
    bus.start(store);
    await vi.waitFor(() => expect(first).toHaveBeenCalledTimes(1));
    expect(selectBrowserViewOwners(store.getState())).toEqual({ gone: chatId });
    bus.snapshot(browserStatusKey, status);
    await vi.waitFor(() =>
      expect(selectBrowserViewOwners(store.getState())).toEqual({}),
    );
    store.dispatch(switchWorkspace(DEFAULT_WORKSPACE_ID));
    expect(selectBrowserViewOwners(store.getState())).toEqual({
      hidden: chatId,
    });
  });

  it("does not let an automatic hint move another chat's background view", () => {
    const first = createDefaultChatState();
    const second = createDefaultChatState();
    const a = first.current_thread_id;
    const b = second.current_thread_id;
    const chat = {
      ...second,
      open_thread_ids: [a, b],
      threads: { ...first.threads, ...second.threads },
    };
    const store = setUpStore({ chat });
    store.dispatch(openTab(`chat:${a}`));
    store.dispatch(showBrowserTabForChat({ chatId: a, tabId: "owned" }));
    store.dispatch(openTab(`chat:${b}`));
    store.dispatch(
      openBrowserTabForChat({ chatId: b, tabId: "owned", automatic: true }),
    );
    expect(selectBrowserViewOwners(store.getState())).toEqual({ owned: a });
    expect(store.getState().browserViews.awaitingTabs).toEqual({});
    store.dispatch(openBrowserTabForChat({ chatId: b, tabId: "owned" }));
    expect(selectBrowserViewOwners(store.getState())).toEqual({ owned: b });
  });

  it("ignores hints for a chat belonging only to another workspace", () => {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const store = setUpStore({ chat });
    store.dispatch(openTab(`chat:${chatId}`));
    store.dispatch(createWorkspace({ name: "Second" }));
    const state = store.getState();
    expect(state.workspace.tabs).toEqual([]);
    expect(state.chat.open_thread_ids).toContain(chatId);
    store.dispatch(
      openBrowserTabForChat({ chatId, tabId: "hidden", automatic: true }),
    );
    expect(store.getState().workspace).toEqual(state.workspace);
    expect(store.getState().browserViews.awaitingTabs).toEqual({});
  });

  it("opens next to the focused chat when no chat is given", () => {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const store = setUpStore({ chat });
    store.dispatch(openTab(`chat:${chatId}`));
    store.dispatch(openBrowserTabForChat({ tabId: "tab-1" }));
    expect(selectBrowserViewOwners(store.getState())).toEqual({
      "tab-1": chatId,
    });
  });

  it("waits for the chat snapshot before opening", () => {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    chat.threads[chatId].snapshot_received = false;
    const store = setUpStore({ chat });
    store.dispatch(openTab(`chat:${chatId}`));
    store.dispatch(openBrowserTabForChat({ chatId, tabId: "tab-1" }));
    expect(selectBrowserViewOwners(store.getState())).toEqual({});
  });
});

describe("browser workspace middleware: busy and conflict statuses", () => {
  const live = (tabs: ReturnType<typeof tab>[], fields = {}) => ({
    project_id: browserTestProjectId,
    running: true,
    connected: true,
    runtime_id: "r",
    active_tab: null,
    tabs,
    ...fields,
  });

  function storeWithViews(tabIds: string[]) {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const store = setUpStore({ chat });
    store.dispatch(openTab(`chat:${chatId}`));
    for (const tabId of tabIds)
      store.dispatch(showBrowserTabForChat({ chatId, tabId }));
    const bus = browserEventBus(live(tabIds.map((id) => tab(id))));
    const onStatus = vi.fn();
    store.dispatch(subscribeToBus({ topic: "browser.status" }, onStatus));
    bus.start(store);
    return { store, chatId, bus, onStatus };
  }

  it("never prunes views on busy statuses and keeps the last live tab list", async () => {
    const { store, chatId, bus, onStatus } = storeWithViews(["t1"]);
    await vi.waitFor(() => expect(onStatus).toHaveBeenCalledTimes(1));
    for (let i = 0; i < 3; ++i) bus.status(live([], { busy: true }));
    await vi.waitFor(() => expect(onStatus).toHaveBeenCalledTimes(4));
    expect(selectBrowserViewOwners(store.getState())).toEqual({ t1: chatId });
    const status = selectProjectBrowserStatus(store.getState());
    expect(status?.busy).toBe(true);
    expect(status?.tabs.map((item) => item.tab_id)).toEqual(["t1"]);
  });

  it("does not accept a status naming a different project", async () => {
    const { store, chatId, bus, onStatus } = storeWithViews(["t1"]);
    await vi.waitFor(() => expect(onStatus).toHaveBeenCalledTimes(1));
    bus.status(live([], { project_id: "other-project" }));
    await vi.waitFor(() => expect(onStatus).toHaveBeenCalledTimes(2));
    expect(selectProjectBrowserStatus(store.getState())).toBeUndefined();
    expect(selectBrowserViewOwners(store.getState())).toEqual({ t1: chatId });
  });

  it("ignores status-shaped command responses and prunes when a live tab disappears from the bus", async () => {
    const { store, chatId, bus, onStatus } = storeWithViews(["t1", "t2"]);
    await vi.waitFor(() => expect(onStatus).toHaveBeenCalledTimes(1));
    const before = bus.controls.length;
    server.use(
      http.post("*/v1/browser/project/navigate", () =>
        HttpResponse.json(live([tab("t1")])),
      ),
    );
    await store
      .dispatch(
        browserApi.endpoints.projectBrowserNavigate.initiate({
          op: "reload",
          tab_id: "t1",
        }),
      )
      .unwrap();
    expect(selectProjectBrowserStatus(store.getState())?.tabs).toHaveLength(2);
    expect(selectBrowserViewOwners(store.getState())).toEqual({
      t1: chatId,
      t2: chatId,
    });
    expect(bus.controls).toHaveLength(before);
    bus.status(live([tab("t1")]));
    await vi.waitFor(() =>
      expect(selectBrowserViewOwners(store.getState())).toEqual({ t1: chatId }),
    );
  });

  it.each([false, true])(
    "replays a deferred view only in the original workspace (switched: %s)",
    (switched) => {
      const chat = createDefaultChatState();
      const chatId = chat.current_thread_id;
      chat.threads[chatId].snapshot_received = false;
      const store = setUpStore({ chat });
      store.dispatch(openTab(`chat:${chatId}`));
      store.dispatch(openBrowserTabForChat({ chatId, tabId: "tab-1" }));
      expect(selectBrowserViewOwners(store.getState())).toEqual({});
      if (switched)
        store.dispatch(createWorkspace({ name: "Copy", copy: true }));
      store.dispatch(
        applyChatEvent({
          chat_id: chatId,
          seq: "1",
          type: "snapshot",
          thread: {
            id: chatId,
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
          messages: [],
          background_agents: [],
        }),
      );
      expect(selectBrowserViewOwners(store.getState())).toEqual(
        switched
          ? {}
          : {
              "tab-1": chatId,
            },
      );
    },
  );
});

describe("browser workspace middleware: shell tab events", () => {
  function storeWithWindow(tabIds: string[]) {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const store = setUpStore({ chat });
    store.dispatch(openTab(`chat:${chatId}`));
    for (const tabId of tabIds)
      store.dispatch(showBrowserTabForChat({ chatId, tabId }));
    const history = shellHistory("runtime-a");
    applyShellFixture(
      store,
      history.snapshot(tabIds.map((id) => shellTab(id))),
    );
    const leafOf = (tabId: string) => {
      const group = store.getState().workspace.groups[`chat:${chatId}`];
      return group ? findLeafByTab(group.root, `browser:${tabId}`) : null;
    };
    return { store, chatId, history, leafOf };
  }

  const created = (
    tabId: string,
    opener: string | null,
    disposition: "foreground" | "background" | "popup",
  ) =>
    ({
      type: "tab_created",
      tab: shellTab(tabId, { opener_tab_id: opener, initiator: "page" }),
      opener_tab_id: opener,
      disposition,
      initiator: "page",
    }) as const;

  const beforeunload = (tabId: string, duringAgent: boolean) =>
    ({
      type: "dialog_opened",
      tab_id: tabId,
      dialog: {
        dialog_id: `d-${tabId}`,
        kind: "beforeunload",
        message: "",
        default_prompt: "",
        frame_origin: "https://example.test",
        during_agent: duringAgent,
        opened_ms: 1,
      },
    }) as const;

  it("brings a tab forward when its leave-page prompt opens for the user", () => {
    const { store, history, leafOf } = storeWithWindow(["t1", "t2"]);
    expect(leafOf("t1")?.activeTabId).toBe("browser:t2");
    applyShellFixture(store, history.next(beforeunload("t1", true)));
    expect(leafOf("t1")?.activeTabId).toBe("browser:t2");
    applyShellFixture(store, history.next(beforeunload("t1", false)));
    expect(leafOf("t1")?.activeTabId).toBe("browser:t1");
  });

  it("keeps a delayed leave-page prompt in its original workspace", () => {
    const { store, history, chatId } = storeWithWindow(["t1"]);
    store.dispatch(browserTabCloseStarted("t1"));
    store.dispatch(createWorkspace({ name: "Other", copy: true }));
    store.dispatch(closeTab("browser:t1"));
    expect(selectBrowserViewOwners(store.getState())).toEqual({});
    applyShellFixture(store, history.next(beforeunload("t1", false)));
    expect(selectBrowserViewOwners(store.getState())).toEqual({});
    store.dispatch(switchWorkspace(DEFAULT_WORKSPACE_ID));
    expect(selectBrowserViewOwners(store.getState())).toEqual({ t1: chatId });
  });

  it("shows a foreground popup right after its opener and activates it", () => {
    const { store, history, leafOf } = storeWithWindow(["t1", "t2"]);
    applyShellFixture(store, history.next(created("p1", "t1", "foreground")));
    expect(leafOf("p1")?.tabIds).toEqual([
      "browser:t1",
      "browser:p1",
      "browser:t2",
    ]);
    expect(leafOf("p1")?.activeTabId).toBe("browser:p1");
  });

  it("adds a background tab next to its opener without activating it", () => {
    const { store, history, leafOf } = storeWithWindow(["t1", "t2"]);
    applyShellFixture(store, history.next(created("p1", "t1", "background")));
    expect(leafOf("p1")?.tabIds).toEqual([
      "browser:t1",
      "browser:p1",
      "browser:t2",
    ]);
    expect(leafOf("p1")?.activeTabId).toBe("browser:t2");
  });

  it("shows only tabs whose opener is shown here", () => {
    const { store, history } = storeWithWindow(["t1"]);
    applyShellFixture(
      store,
      history.next(created("p1", "elsewhere", "foreground")),
      history.next(created("a1", null, "foreground")),
      history.next(created("p2", "t1", "popup")),
    );
    expect(Object.keys(selectBrowserViewOwners(store.getState()))).toEqual([
      "t1",
      "p2",
    ]);
  });

  it("closes a view as soon as its tab closes", () => {
    const { store, history } = storeWithWindow(["t1", "t2"]);
    applyShellFixture(
      store,
      history.next({ type: "tab_closed", tab_id: "t1", reason: "page" }),
    );
    expect(Object.keys(selectBrowserViewOwners(store.getState()))).toEqual([
      "t2",
    ]);
  });

  it("removes a closed tab from both layouts without pruning live hidden views", () => {
    const { store, history } = storeWithWindow(["shared", "hidden"]);
    store.dispatch(createWorkspace({ name: "Copy", copy: true }));
    store.dispatch(closeTab("browser:hidden"));
    expect(Object.keys(selectBrowserViewOwners(store.getState()))).toEqual([
      "shared",
    ]);
    applyShellFixture(
      store,
      history.next({ type: "tab_closed", tab_id: "shared", reason: "page" }),
    );
    expect(selectBrowserViewOwners(store.getState())).toEqual({});
    store.dispatch(switchWorkspace(DEFAULT_WORKSPACE_ID));
    expect(Object.keys(selectBrowserViewOwners(store.getState()))).toEqual([
      "hidden",
    ]);
  });

  it("acts only on events the shell state applied", () => {
    const { store, history, chatId } = storeWithWindow(["t1"]);
    const popup = history.next(created("p1", "t1", "foreground"));
    applyShellFixture(store, popup);
    expect(selectBrowserViewOwners(store.getState())).toEqual({
      t1: chatId,
      p1: chatId,
    });
    store.dispatch(closeTab("browser:p1"));
    applyShellFixture(
      store,
      popup,
      history.at(history.seq + 5, created("p2", "t1", "foreground")),
    );
    expect(selectBrowserViewOwners(store.getState())).toEqual({
      t1: chatId,
    });
  });

  it.each(["off", "paused"] as const)(
    "activates user and page tabs but places agent tabs inactive with follow %s",
    (follow) => {
      const { store, history, leafOf } = storeWithWindow(["t1", "t2"]);
      const leafId = leafOf("t1")?.id ?? "";
      store.dispatch(followAgentSet({ leafId, enabled: follow === "paused" }));
      if (follow === "paused")
        store.dispatch(
          followAgentPaused({ leafId, until_ms: Date.now() + 60_000 }),
        );
      const opened = (tabId: string, initiator: "user" | "page" | "agent") =>
        history.next({
          type: "tab_created",
          tab: shellTab(tabId, { opener_tab_id: "t1", initiator }),
          opener_tab_id: "t1",
          disposition: "foreground",
          initiator,
        });
      applyShellFixture(store, opened("u1", "user"));
      expect(leafOf("u1")?.activeTabId).toBe("browser:u1");
      applyShellFixture(store, opened("p1", "page"));
      expect(leafOf("p1")?.activeTabId).toBe("browser:p1");
      applyShellFixture(store, opened("a1", "agent"));
      expect(leafOf("a1")?.tabIds).toEqual([
        "browser:t1",
        "browser:a1",
        "browser:p1",
        "browser:u1",
        "browser:t2",
      ]);
      expect(leafOf("a1")?.activeTabId).toBe("browser:p1");
    },
  );

  it("forgets an agent that moved on and finished once ten seconds pass", () => {
    const { store, history } = storeWithWindow(["t1", "t2"]);
    const recent = (tabId: string, now: number) =>
      selectBrowserAgentRecentlyActive(
        store.getState(),
        "runtime-a",
        tabId,
        now,
      );
    const agent = {
      chat_id: "chat-1",
      root_chat_id: null,
      batch_id: "b1",
      since_ms: 1,
      step: null,
    };
    const activity = (tabId: string, phase: "start" | "step" | "tab" | "end") =>
      history.next({
        type: "agent_activity",
        tab_id: tabId,
        chat_id: "chat-1",
        root_chat_id: null,
        batch_id: "b1",
        phase,
        ...(phase === "end" ? { ok: true } : {}),
      });
    applyShellFixture(
      store,
      history.next({ type: "tab_updated", tab_id: "t1", patch: { agent } }),
      activity("t1", "start"),
    );
    const moved = Date.now();
    expect(recent("t1", moved + 60_000)).toBe(true);
    applyShellFixture(
      store,
      history.next({
        type: "tab_updated",
        tab_id: "t1",
        patch: { agent: null },
      }),
      activity("t1", "step"),
      history.next({ type: "tab_updated", tab_id: "t2", patch: { agent } }),
      activity("t2", "tab"),
      activity("t2", "end"),
      history.next({
        type: "tab_updated",
        tab_id: "t2",
        patch: { agent: null },
      }),
    );
    const ended = Date.now();
    expect(recent("t1", ended + 9_000)).toBe(true);
    expect(recent("t1", ended + 10_500)).toBe(false);
    expect(recent("t2", ended + 9_000)).toBe(true);
    expect(recent("t2", ended + 10_500)).toBe(false);
  });

  it("counts only agent activity the shell state accepted", () => {
    const { store, history } = storeWithWindow(["t1"]);
    const event = history.next({
      type: "agent_activity",
      tab_id: "t1",
      chat_id: "chat-1",
      root_chat_id: null,
      batch_id: "b1",
      phase: "end",
      ok: true,
    });
    applyShellFixture(store, event);
    const accepted = Date.now();
    const later = vi.spyOn(Date, "now").mockReturnValue(accepted + 20_000);
    applyShellFixture(store, event);
    later.mockRestore();
    expect(
      selectBrowserAgentRecentlyActive(
        store.getState(),
        "runtime-a",
        "t1",
        accepted + 20_000,
      ),
    ).toBe(false);
  });

  it("remembers agent activity on a tab for ten seconds", () => {
    const { store, history } = storeWithWindow(["t1"]);
    const recent = (now: number) =>
      selectBrowserAgentRecentlyActive(
        store.getState(),
        "runtime-a",
        "t1",
        now,
      );
    expect(recent(Date.now())).toBe(false);
    applyShellFixture(
      store,
      history.next({
        type: "agent_activity",
        tab_id: "t1",
        chat_id: "chat-1",
        root_chat_id: null,
        batch_id: "b1",
        phase: "start",
      }),
    );
    expect(recent(Date.now())).toBe(true);
    applyShellFixture(
      store,
      history.next({
        type: "agent_activity",
        tab_id: "t1",
        chat_id: "chat-1",
        root_chat_id: null,
        batch_id: "b1",
        phase: "end",
        ok: true,
      }),
    );
    const ended = Date.now();
    expect(recent(ended + 9_000)).toBe(true);
    expect(recent(ended + 10_500)).toBe(false);
  });
});
