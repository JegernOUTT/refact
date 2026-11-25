import { addListener } from "@reduxjs/toolkit";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { browserEventBus } from "../../__fixtures__/browserEventBus";
import type { AppStore } from "../../app/store";
import type { ChatEventEnvelope } from "../../services/refact/chatSubscription";
import { applyChatEvent } from "../Chat/Thread/actions";
import { collectTabIds, findLeafByTab } from "../ChatPanes/panesTree";
import { createDefaultChatState, render } from "../../utils/test-utils";
import {
  applyShellEvents,
  followAgentPaused,
  followAgentSet,
  selectFollowAgent,
  shellChannelClosed,
} from "../Browser/shell/browserShellSlice";
import {
  applyShellFixture,
  shellHistory,
  shellTab,
} from "../Browser/shell/testUtils";
import { BROWSER_SHELL_HEALTHY_AFTER_MS } from "../Browser/shell/useBrowserShellEvents";
import {
  projectBrowserOpenHint,
  useProjectBrowserAutoOpen,
} from "./useProjectBrowserAutoOpen";
import {
  closeTab,
  focusPane,
  insertBrowserTab,
  openTab,
  selectBrowserViewOwners,
  selectBrowserWindows,
  selectChatHasBrowserTab,
  selectWorkspaceFocusedChatId,
  showBrowserTabForChat,
  splitPaneWithSurface,
} from "./workspaceSlice";

function Subscriber() {
  useProjectBrowserAutoOpen();
  return null;
}

function twoChatState() {
  const first = createDefaultChatState();
  const second = createDefaultChatState();
  const a = first.current_thread_id;
  const b = second.current_thread_id;
  return {
    a,
    b,
    chat: {
      ...first,
      current_thread_id: b,
      open_thread_ids: [a, b],
      threads: { ...first.threads, ...second.threads },
    },
  };
}

type WireMessage = Extract<
  ChatEventEnvelope,
  { type: "message_added" }
>["message"];

const wireToolMessage = (
  toolCallId: string,
  hint: Record<string, unknown>,
): WireMessage =>
  ({
    role: "tool",
    tool_call_id: toolCallId,
    message_id: toolCallId,
    content: "done",
    tool_failed: false,
    browser_project: hint,
  }) as WireMessage;

const browserHint = (tabId: string | null, tabName: string | null) => ({
  open_browser_tab: true,
  runtime_id: "runtime-a",
  tab_id: tabId,
  tab_name: tabName,
});

const toolResult = (
  chatId: string,
  toolCallId: string,
  tabId: string | null,
  type: "message_added" | "message_updated" = "message_added",
  tabName: string | null = null,
) => {
  const message = wireToolMessage(toolCallId, browserHint(tabId, tabName));
  return applyChatEvent(
    type === "message_added"
      ? { chat_id: chatId, seq: toolCallId, type, index: 0, message }
      : {
          chat_id: chatId,
          seq: toolCallId,
          type,
          message_id: toolCallId,
          message,
        },
  );
};

const snapshotWith = (chatId: string, messages: WireMessage[]) =>
  applyChatEvent({
    chat_id: chatId,
    seq: "snapshot",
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
    messages,
    background_agents: [],
  });

const snapshotChunk = (chatId: string, messages: WireMessage[]) =>
  applyChatEvent({
    chat_id: chatId,
    seq: "chunk",
    type: "snapshot_chunk",
    chunk_index: 0,
    chunk_count: 1,
    messages,
  });

function setup() {
  const { a, b, chat } = twoChatState();
  const { store } = render(<Subscriber />, { preloadedState: { chat } });
  browserEventBus({ running: false, connected: false, tabs: [] }).start(store);
  store.dispatch(openTab(`chat:${a}`));
  store.dispatch(openTab(`chat:${b}`));
  return { a, b, store };
}

const shown = (store: AppStore, chatId: string, tabId: string) =>
  selectChatHasBrowserTab(store.getState(), chatId, tabId);

describe("project browser auto-open", () => {
  it("parses only shared-browser tool hints with a tab id", () => {
    const event = toolResult("chat", "call-1", "tab-1").payload;
    expect(projectBrowserOpenHint(event)).toEqual({
      toolCallId: "call-1",
      tabId: "tab-1",
      tabName: null,
    });
    const legacy = applyChatEvent({
      chat_id: "chat",
      seq: "1",
      type: "message_added",
      index: 0,
      message: wireToolMessage("call-2", {
        open_browser_tab: true,
        decision_required: true,
      }),
    }).payload;
    expect(projectBrowserOpenHint(legacy)).toBeUndefined();
  });

  it("reads the hint from the flattened wire message, not from extra", () => {
    const nested = applyChatEvent({
      chat_id: "chat",
      seq: "1",
      type: "message_added",
      index: 0,
      message: {
        role: "tool",
        tool_call_id: "call-3",
        content: "done",
        extra: { browser_project: browserHint("tab-1", null) },
      },
    }).payload;
    expect(projectBrowserOpenHint(nested)).toBeUndefined();
    const { b, store } = setup();
    store.dispatch(toolResult(b, "call-1", "tab-1", "message_added", "Docs"));
    expect(shown(store, b, "tab-1")).toBe(true);
    expect(store.getState().browserViews.names).toEqual({ "tab-1": "Docs" });
  });

  it("records snapshot hints as history without reopening their views", () => {
    const { b, store } = setup();
    store.dispatch(
      snapshotWith(b, [
        wireToolMessage("call-old", browserHint("tab-old", "Old docs")),
      ]),
    );
    expect(shown(store, b, "tab-old")).toBe(false);
    expect(store.getState().browserViews.names).toEqual({
      "tab-old": "Old docs",
    });
    store.dispatch(toolResult(b, "call-old", "tab-old", "message_updated"));
    expect(shown(store, b, "tab-old")).toBe(false);
    store.dispatch(toolResult(b, "call-new", "tab-old"));
    expect(shown(store, b, "tab-old")).toBe(true);
  });

  it("opens next to the visible chat as a row split, chat left and browser right", () => {
    const { b, store } = setup();
    store.dispatch(toolResult(b, "call-1", "tab-1"));
    const workspace = store.getState().workspace;
    const group = workspace.groups[`chat:${b}`];
    expect(workspace.activeTabId).toBe(`chat:${b}`);
    expect(group?.root.kind).toBe("split");
    if (group?.root.kind !== "split") return;
    expect(group.root.dir).toBe("row");
    expect(group.root.children.map((child) => collectTabIds(child))).toEqual([
      [`chat:${b}`],
      ["browser:tab-1"],
    ]);
    expect(group.focusedLeafId).toBe(
      findLeafByTab(group.root, `chat:${b}`)?.id,
    );
  });

  it("adds a background chat's view to its own group without switching the visible group", () => {
    const { a, b, store } = setup();
    const visibleBefore = store.getState().workspace.activeTabId;
    store.dispatch(toolResult(a, "call-1", "tab-1"));
    const workspace = store.getState().workspace;
    expect(shown(store, a, "tab-1")).toBe(true);
    expect(workspace.activeTabId).not.toBe(`chat:${a}`);
    const visible = workspace.groups[workspace.activeTabId ?? ""];
    expect(visible && collectTabIds(visible.root)).toEqual([`chat:${b}`]);
    expect(visibleBefore).toBeTruthy();
  });

  it("joins a second tab to the existing browser leaf", () => {
    const { b, store } = setup();
    store.dispatch(toolResult(b, "call-1", "tab-1"));
    store.dispatch(toolResult(b, "call-2", "tab-2"));
    const group = store.getState().workspace.groups[`chat:${b}`];
    expect(group?.root.kind === "split" && group.root.children.length).toBe(2);
    expect(group && findLeafByTab(group.root, "browser:tab-2")?.tabIds).toEqual(
      ["browser:tab-1", "browser:tab-2"],
    );
  });

  it("reopens after a close on a new tool call but never for the same call", () => {
    const { b, store } = setup();
    store.dispatch(toolResult(b, "call-1", "tab-1"));
    expect(shown(store, b, "tab-1")).toBe(true);
    store.dispatch(closeTab("browser:tab-1"));
    expect(shown(store, b, "tab-1")).toBe(false);
    store.dispatch(toolResult(b, "call-1", "tab-1", "message_updated"));
    expect(shown(store, b, "tab-1")).toBe(false);
    store.dispatch(toolResult(b, "call-2", "tab-1"));
    expect(shown(store, b, "tab-1")).toBe(true);
  });

  it("keeps the tool-provided name for the tab title", () => {
    const { b, store } = setup();
    store.dispatch(toolResult(b, "call-1", "tab-1", "message_added", "Docs"));
    expect(store.getState().browserViews.names).toEqual({ "tab-1": "Docs" });
    expect(selectBrowserViewOwners(store.getState())).toEqual({
      "tab-1": b,
    });
  });

  it("waits for the chat snapshot before handling a hint", () => {
    const { a, b, chat } = twoChatState();
    chat.threads[b].snapshot_received = false;
    const { store } = render(<Subscriber />, { preloadedState: { chat } });
    browserEventBus({ running: false, connected: false, tabs: [] }).start(
      store,
    );
    store.dispatch(openTab(`chat:${a}`));
    store.dispatch(openTab(`chat:${b}`));
    store.dispatch(toolResult(b, "call-1", "tab-1"));
    expect(shown(store, b, "tab-1")).toBe(false);
    expect(store.getState().browserViews.handledHints).toEqual({});
  });

  it("opens nothing for a hint without a tab id and dedupes it by tool call", () => {
    const { b, store } = setup();
    store.dispatch(toolResult(b, "call-1", null, "message_added", "Docs"));
    expect(selectBrowserViewOwners(store.getState())).toEqual({});
    expect(store.getState().browserViews.names).toEqual({});
    expect(store.getState().browserViews.handledHints).toEqual({
      [b]: ["call-1"],
    });
    store.dispatch(toolResult(b, "call-1", null, "message_updated"));
    expect(store.getState().browserViews.handledHints).toEqual({
      [b]: ["call-1"],
    });
    expect(selectBrowserViewOwners(store.getState())).toEqual({});
  });

  it("never moves a view out of the visible chat for a background chat's hint", () => {
    const { a, b, store } = setup();
    store.dispatch(toolResult(b, "call-1", "tab-1"));
    store.dispatch(toolResult(a, "call-2", "tab-1"));
    expect(selectBrowserViewOwners(store.getState())).toEqual({ "tab-1": b });
    expect(store.getState().workspace.activeTabId).toBe(`chat:${b}`);
  });

  it("keeps focus on the focused chat when a split neighbour opens a tab", () => {
    const { a, b, store } = setup();
    const workspace = store.getState().workspace;
    const key = workspace.activeTabId ?? "";
    const leaf = findLeafByTab(
      workspace.groups[key]?.root ?? {
        kind: "leaf",
        id: "x",
        tabIds: [],
        activeTabId: null,
      },
      `chat:${a}`,
    );
    if (!leaf) throw new Error("missing chat leaf");
    store.dispatch(
      splitPaneWithSurface({
        tabId: key,
        leafId: leaf.id,
        surfaceKey: `chat:${b}`,
        dir: "row",
        placement: "after",
      }),
    );
    const active = store.getState().workspace.activeTabId ?? "";
    const left = findLeafByTab(
      store.getState().workspace.groups[active]?.root ?? {
        kind: "leaf",
        id: "x",
        tabIds: [],
        activeTabId: null,
      },
      `chat:${a}`,
    );
    if (!left) throw new Error("missing left leaf");
    store.dispatch(focusPane({ tabId: active, leafId: left.id }));
    store.dispatch(toolResult(b, "call-1", "tab-1"));
    expect(store.getState().workspace.activeTabId).toBe(active);
    expect(selectWorkspaceFocusedChatId(store.getState())).toBe(a);
    expect(shown(store, b, "tab-1")).toBe(true);
  });

  it("drops hints from chats without a workspace view", () => {
    const { chat } = twoChatState();
    const id = chat.current_thread_id;
    const { store } = render(<Subscriber />, {
      preloadedState: { chat: { ...chat, open_thread_ids: [] } },
    });
    store.dispatch(toolResult(id, "call-1", "tab-1"));
    expect(selectBrowserViewOwners(store.getState())).toEqual({});
  });

  it("handles a snapshot's hints with a single store update", () => {
    const { b, store } = setup();
    let updates = 0;
    const unsubscribe = store.subscribe(() => {
      updates += 1;
    });
    store.dispatch(
      snapshotChunk(
        b,
        Array.from({ length: 300 }, (_, index) =>
          wireToolMessage(`old-${index}`, browserHint("tab-old", "Docs")),
        ),
      ),
    );
    unsubscribe();
    expect(updates).toBe(2);
    expect(store.getState().browserViews.handledHints[b]).toHaveLength(256);
    expect(store.getState().browserViews.names).toEqual({ "tab-old": "Docs" });
    expect(selectBrowserViewOwners(store.getState())).toEqual({});
  });

  it("keeps each chat's handled calls when another chat replays a large snapshot", () => {
    const { a, b, store } = setup();
    store.dispatch(toolResult(b, "call-1", "tab-1"));
    store.dispatch(closeTab("browser:tab-1"));
    store.dispatch(
      snapshotChunk(
        a,
        Array.from({ length: 300 }, (_, index) =>
          wireToolMessage(`old-${index}`, browserHint("tab-old", null)),
        ),
      ),
    );
    store.dispatch(toolResult(b, "call-1", "tab-1", "message_updated"));
    expect(selectBrowserViewOwners(store.getState())).toEqual({});
  });
});

describe("project browser auto-open next to follow-the-agent", () => {
  const NOW = 1_700_000_000_000;

  beforeEach(() => {
    vi.useFakeTimers({ toFake: ["Date"] });
    vi.setSystemTime(NOW);
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  function channelLive(store: AppStore, liveForMs: number) {
    vi.setSystemTime(NOW);
    applyShellFixture(
      store,
      shellHistory("runtime-a").snapshot([shellTab("tab-1")]),
    );
    vi.setSystemTime(NOW + liveForMs);
  }

  it("leaves a hinted tab to follow-the-agent while the event channel is healthy, keeping the call and name on record", () => {
    const { b, store } = setup();
    channelLive(store, BROWSER_SHELL_HEALTHY_AFTER_MS);
    store.dispatch(toolResult(b, "call-1", "tab-1", "message_added", "Docs"));
    expect(shown(store, b, "tab-1")).toBe(false);
    expect(store.getState().browserViews.names).toEqual({ "tab-1": "Docs" });
    expect(store.getState().browserViews.handledHints).toEqual({
      [b]: ["call-1"],
    });
    expect(store.getState().browserViews.awaitingTabs).toEqual({});
  });

  it("keeps opening hinted tabs until the channel has been live for a full second", () => {
    const { b, store } = setup();
    channelLive(store, BROWSER_SHELL_HEALTHY_AFTER_MS - 1);
    store.dispatch(toolResult(b, "call-1", "tab-1"));
    expect(shown(store, b, "tab-1")).toBe(true);
    vi.setSystemTime(NOW + BROWSER_SHELL_HEALTHY_AFTER_MS);
    store.dispatch(toolResult(b, "call-2", "tab-2"));
    expect(shown(store, b, "tab-2")).toBe(false);
  });

  it("falls back to opening hinted tabs when the event channel drops", () => {
    const { b, store } = setup();
    channelLive(store, 2 * BROWSER_SHELL_HEALTHY_AFTER_MS);
    store.dispatch(toolResult(b, "call-1", "tab-1"));
    expect(shown(store, b, "tab-1")).toBe(false);
    store.dispatch(shellChannelClosed({ error: "Connection lost" }));
    store.dispatch(toolResult(b, "call-2", "tab-2"));
    expect(shown(store, b, "tab-2")).toBe(true);
  });

  it("never opens a call it skipped while healthy when that call updates after the channel drops", () => {
    const { b, store } = setup();
    channelLive(store, 2 * BROWSER_SHELL_HEALTHY_AFTER_MS);
    store.dispatch(toolResult(b, "call-1", "tab-1"));
    store.dispatch(shellChannelClosed({ error: "Connection lost" }));
    store.dispatch(toolResult(b, "call-1", "tab-1", "message_updated"));
    expect(shown(store, b, "tab-1")).toBe(false);
  });

  it("shows the agent's tab once through follow-the-agent and records the hint without opening it again", () => {
    const { b, store } = setup();
    const history = shellHistory("runtime-a");
    applyShellFixture(store, history.snapshot([shellTab("tab-1")]));
    vi.setSystemTime(NOW + 2 * BROWSER_SHELL_HEALTHY_AFTER_MS);
    store.dispatch(
      applyShellEvents([
        history.next({
          type: "agent_activity",
          tab_id: "tab-1",
          chat_id: b,
          root_chat_id: null,
          batch_id: "batch-1",
          phase: "start",
        }),
      ]),
    );
    expect(shown(store, b, "tab-1")).toBe(true);
    store.dispatch(toolResult(b, "call-1", "tab-1"));
    expect(
      selectBrowserWindows(store.getState()).map((window) => window.tabIds),
    ).toEqual([["tab-1"]]);
    expect(store.getState().browserViews.handledHints).toEqual({
      [b]: ["call-1"],
    });
  });

  it("switches following on for a window a hint opens and leaves a user-created window alone", () => {
    const { a, b, store } = setup();
    store.dispatch(showBrowserTabForChat({ chatId: a, tabId: "tab-9" }));
    store.dispatch(toolResult(b, "call-1", "tab-1"));
    store.dispatch(toolResult(a, "call-2", "tab-8"));
    const follow = (chatId: string) => {
      const window = selectBrowserWindows(store.getState()).find(
        (candidate) => candidate.chatId === chatId,
      );
      return window
        ? selectFollowAgent(store.getState(), window.leafId)
        : undefined;
    };
    expect(follow(b)?.enabled).toBe(true);
    expect(follow(a)?.enabled ?? false).toBe(false);
    const userWindow = selectBrowserWindows(store.getState()).find(
      (window) => window.chatId === a,
    );
    expect(userWindow?.tabIds).toEqual(["tab-9", "tab-8"]);
    expect(userWindow?.activeTabId).toBe("tab-9");
  });

  const windowOfChat = (store: AppStore, chatId: string) =>
    selectBrowserWindows(store.getState()).find(
      (window) => window.chatId === chatId,
    );

  function recordPlacements(store: AppStore) {
    const placements: string[] = [];
    store.dispatch(
      addListener({
        predicate: () => true,
        effect: (action) => {
          if (
            insertBrowserTab.match(action) ||
            showBrowserTabForChat.match(action)
          )
            placements.push(action.payload.tabId);
        },
      }),
    );
    return placements;
  }

  const agentStart = (chatId: string, tabId: string) => ({
    type: "agent_activity" as const,
    tab_id: tabId,
    chat_id: chatId,
    root_chat_id: null,
    batch_id: "batch-1",
    phase: "start" as const,
  });

  function openRuntimeTabs(store: AppStore, ...tabIds: string[]) {
    const history = shellHistory("runtime-a");
    applyShellFixture(
      store,
      history.snapshot(tabIds.map((tabId) => shellTab(tabId))),
    );
    return history;
  }

  const arrangements = {
    off: (store: AppStore, chatId: string) => {
      store.dispatch(showBrowserTabForChat({ chatId, tabId: "tab-1" }));
    },
    paused: (store: AppStore, chatId: string) => {
      store.dispatch(
        showBrowserTabForChat({ chatId, tabId: "tab-1", automatic: true }),
      );
      const leafId = windowOfChat(store, chatId)?.leafId ?? "";
      store.dispatch(followAgentPaused({ leafId, until_ms: NOW + 5_000 }));
    },
  };

  describe.each(["off", "paused"] as const)("a window that is %s", (state) => {
    it("keeps the agent's tab inactive when the hint comes first and the event second", () => {
      const { b, store } = setup();
      arrangements[state](store, b);
      const history = openRuntimeTabs(store, "tab-1", "tab-2");
      const placements = recordPlacements(store);
      store.dispatch(toolResult(b, "call-1", "tab-2"));
      store.dispatch(applyShellEvents([history.next(agentStart(b, "tab-2"))]));
      expect(windowOfChat(store, b)?.tabIds).toEqual(["tab-1", "tab-2"]);
      expect(windowOfChat(store, b)?.activeTabId).toBe("tab-1");
      expect(placements).toEqual(["tab-2"]);
    });

    it("keeps the agent's tab inactive when the event comes first and the hint second", () => {
      const { b, store } = setup();
      arrangements[state](store, b);
      const history = openRuntimeTabs(store, "tab-1", "tab-2");
      const placements = recordPlacements(store);
      store.dispatch(applyShellEvents([history.next(agentStart(b, "tab-2"))]));
      store.dispatch(toolResult(b, "call-1", "tab-2"));
      expect(windowOfChat(store, b)?.tabIds).toEqual(["tab-1", "tab-2"]);
      expect(windowOfChat(store, b)?.activeTabId).toBe("tab-1");
      expect(placements).toEqual(["tab-2"]);
    });
  });

  it.each([
    ["the hint first", true],
    ["the event first", false],
  ])(
    "activates the agent's tab exactly once in a window that follows, with %s",
    (_order, hintFirst) => {
      const { b, store } = setup();
      store.dispatch(
        showBrowserTabForChat({ chatId: b, tabId: "tab-1", automatic: true }),
      );
      const leafId = windowOfChat(store, b)?.leafId ?? "";
      store.dispatch(followAgentSet({ leafId, enabled: true }));
      const history = openRuntimeTabs(store, "tab-1", "tab-2");
      const placements = recordPlacements(store);
      const hint = () => store.dispatch(toolResult(b, "call-1", "tab-2"));
      const event = () =>
        store.dispatch(
          applyShellEvents([history.next(agentStart(b, "tab-2"))]),
        );
      if (hintFirst) {
        hint();
        event();
      } else {
        event();
        hint();
      }
      expect(windowOfChat(store, b)?.activeTabId).toBe("tab-2");
      expect(placements).toEqual(["tab-2"]);
    },
  );

  it("activates a hinted tab again once the pause has passed", () => {
    const { b, store } = setup();
    arrangements.paused(store, b);
    store.dispatch(toolResult(b, "call-1", "tab-2"));
    expect(windowOfChat(store, b)?.activeTabId).toBe("tab-1");
    vi.setSystemTime(NOW + 5_001);
    store.dispatch(toolResult(b, "call-2", "tab-3"));
    expect(windowOfChat(store, b)?.activeTabId).toBe("tab-3");
    expect(windowOfChat(store, b)?.tabIds).toEqual(["tab-1", "tab-2", "tab-3"]);
  });

  it("places a hinted tab in the window the follow policy chose when a chat has several", () => {
    const { b, store } = setup();
    store.dispatch(
      showBrowserTabForChat({ chatId: b, tabId: "tab-1", automatic: true }),
    );
    store.dispatch(
      insertBrowserTab({ chatId: b, tabId: "tab-2", activate: false }),
    );
    const first = windowOfChat(store, b);
    store.dispatch(
      splitPaneWithSurface({
        tabId: `chat:${b}`,
        leafId: first?.leafId ?? "",
        surfaceKey: "browser:tab-2",
        dir: "row",
      }),
    );
    const windows = selectBrowserWindows(store.getState()).filter(
      (window) => window.chatId === b,
    );
    expect(windows).toHaveLength(2);
    const [left, right] = windows;
    store.dispatch(followAgentSet({ leafId: left.leafId, enabled: true }));
    store.dispatch(followAgentSet({ leafId: right.leafId, enabled: false }));
    store.dispatch(focusPane({ tabId: `chat:${b}`, leafId: right.leafId }));
    store.dispatch(toolResult(b, "call-1", "tab-9"));
    const landed = selectBrowserWindows(store.getState()).find((window) =>
      window.tabIds.includes("tab-9"),
    );
    expect(landed?.leafId).toBe(right.leafId);
    expect(landed?.activeTabId).toBe("tab-2");
  });
});
