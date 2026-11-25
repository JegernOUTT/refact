import { addListener } from "@reduxjs/toolkit";
import { act } from "react-dom/test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  browserEventBus,
  browserTestProjectId,
} from "../../../__fixtures__/browserEventBus";
import { setUpStore, type AppStore } from "../../../app/store";
import type {
  ShellAgentPhase,
  ShellEvent,
} from "../../../services/refact/browserShellEvents";
import { subscribeToBus } from "../../../services/refact/eventBus/store";
import { findLeafByTab } from "../../ChatPanes/panesTree";
import {
  createDefaultChatState,
  render,
  waitFor,
} from "../../../utils/test-utils";
import {
  closeTab,
  focusPane,
  insertBrowserTab,
  openTab,
  selectBrowserViewOwners,
  selectBrowserWindows,
  showBrowserTabForChat,
  splitPaneWithSurface,
} from "../../Workspace/workspaceSlice";
import {
  browserStatusInterest,
  selectProjectBrowserStatus,
} from "../browserViews";
import {
  applyShellEvents,
  followAgentPaused,
  followAgentSet,
  selectFollowAgent,
} from "./browserShellSlice";
import { applyShellFixture, shellHistory, shellTab } from "./testUtils";
import { FOLLOW_PAUSE_MS, useFollowAgentDriver } from "./useFollowAgent";

const NOW = 1_700_000_000_000;

function Driver() {
  useFollowAgentDriver();
  return null;
}

type History = ReturnType<typeof shellHistory>;

function setup() {
  const first = createDefaultChatState();
  const second = createDefaultChatState();
  const a = first.current_thread_id;
  const b = second.current_thread_id;
  const chat = {
    ...first,
    current_thread_id: b,
    open_thread_ids: [a, b],
    threads: { ...first.threads, ...second.threads },
  };
  const store = setUpStore({ chat });
  render(<Driver />, { store });
  act(() => {
    store.dispatch(openTab(`chat:${a}`));
    store.dispatch(openTab(`chat:${b}`));
  });
  const history = shellHistory("runtime-a");
  return { a, b, store, history };
}

const windowOf = (store: AppStore, chatId: string) =>
  selectBrowserWindows(store.getState()).find(
    (window) => window.chatId === chatId,
  );

const followOf = (store: AppStore, chatId: string) => {
  const window = windowOf(store, chatId);
  return window
    ? selectFollowAgent(store.getState(), window.leafId)
    : undefined;
};

const activity = (
  chatId: string,
  tabId: string,
  phase: ShellAgentPhase,
  options: { batch?: string; root?: string | null } = {},
): ShellEvent => ({
  type: "agent_activity",
  tab_id: tabId,
  chat_id: chatId,
  root_chat_id: options.root ?? null,
  batch_id: options.batch ?? "batch-1",
  phase,
});

function emit(store: AppStore, history: History, ...events: ShellEvent[]) {
  act(() => {
    store.dispatch(
      applyShellEvents(events.map((event) => history.next(event))),
    );
  });
}

function openRuntime(store: AppStore, history: History, tabIds: string[]) {
  act(() => {
    applyShellFixture(
      store,
      history.snapshot(tabIds.map((tabId) => shellTab(tabId))),
    );
  });
}

function agentWindow(store: AppStore, chatId: string, ...tabIds: string[]) {
  act(() => {
    tabIds.forEach((tabId, index) => {
      if (index === 0)
        store.dispatch(
          showBrowserTabForChat({ chatId, tabId, automatic: true }),
        );
      else store.dispatch(insertBrowserTab({ chatId, tabId, activate: false }));
    });
  });
}

const windowOfTab = (store: AppStore, tabId: string) =>
  selectBrowserWindows(store.getState()).find((window) =>
    window.tabIds.includes(tabId),
  );

function trackActive(store: AppStore, chatId: string) {
  const trace: string[] = [];
  let last = windowOf(store, chatId)?.activeTabId ?? null;
  const stop = store.subscribe(() => {
    const now = windowOf(store, chatId)?.activeTabId ?? null;
    if (now === last) return;
    last = now;
    if (now) trace.push(now);
  });
  return { trace, stop };
}

function twoWindows(store: AppStore, chatId: string) {
  agentWindow(store, chatId, "tab-1");
  act(() => {
    store.dispatch(
      insertBrowserTab({ chatId, tabId: "tab-2", activate: false }),
    );
  });
  const first = windowOfTab(store, "tab-2");
  act(() => {
    store.dispatch(
      splitPaneWithSurface({
        tabId: `chat:${chatId}`,
        leafId: first?.leafId ?? "",
        surfaceKey: "browser:tab-2",
        dir: "row",
      }),
    );
  });
  const left = windowOfTab(store, "tab-1");
  const right = windowOfTab(store, "tab-2");
  if (!left || !right || left.leafId === right.leafId)
    throw new Error("expected two browser windows");
  return { left: left.leafId, right: right.leafId };
}

function chatLeafId(store: AppStore, chatId: string) {
  const group = store.getState().workspace.groups[`chat:${chatId}`];
  const leaf = group ? findLeafByTab(group.root, `chat:${chatId}`) : null;
  if (!leaf) throw new Error("expected the chat pane");
  return leaf.id;
}

function recordPlacements(store: AppStore) {
  const placements: { tabId: string; leafId: string | undefined }[] = [];
  store.dispatch(
    addListener({
      predicate: () => true,
      effect: (action) => {
        if (
          insertBrowserTab.match(action) ||
          showBrowserTabForChat.match(action)
        )
          placements.push({
            tabId: action.payload.tabId,
            leafId: action.payload.leafId,
          });
      },
    }),
  );
  return placements;
}

const created = (tabId: string, opener: string): ShellEvent => ({
  type: "tab_created",
  tab: shellTab(tabId, { initiator: "agent", opener_tab_id: opener }),
  opener_tab_id: opener,
  disposition: "foreground",
  initiator: "agent",
});

beforeEach(() => {
  vi.useFakeTimers({ toFake: ["Date"] });
  vi.setSystemTime(NOW);
});

afterEach(() => {
  vi.useRealTimers();
});

describe("follow the agent: activation", () => {
  it("activates the tab the agent starts on, and each tab it moves to", () => {
    const { b, store, history } = setup();
    agentWindow(store, b, "tab-1", "tab-2", "tab-3");
    openRuntime(store, history, ["tab-1", "tab-2", "tab-3"]);
    expect(windowOf(store, b)?.activeTabId).toBe("tab-1");
    emit(store, history, activity(b, "tab-2", "start"));
    expect(windowOf(store, b)?.activeTabId).toBe("tab-2");
    emit(store, history, activity(b, "tab-3", "tab"));
    expect(windowOf(store, b)?.activeTabId).toBe("tab-3");
  });

  it("adds a tab the window lacks and shows it", () => {
    const { b, store, history } = setup();
    agentWindow(store, b, "tab-1");
    openRuntime(store, history, ["tab-1", "tab-9"]);
    emit(store, history, activity(b, "tab-9", "start"));
    expect(windowOf(store, b)?.tabIds).toEqual(["tab-1", "tab-9"]);
    expect(windowOf(store, b)?.activeTabId).toBe("tab-9");
  });

  it("shows a tab no window showed yet from the pushed bus status, without asking the bus for a status", async () => {
    const liveStatus = (tabIds: string[]) => ({
      project_id: browserTestProjectId,
      running: true,
      connected: true,
      runtime_id: "runtime-a",
      active_tab: null,
      tabs: tabIds.map((tabId) => ({
        tab_id: tabId,
        url: `https://example.test/${tabId}`,
        title: tabId,
        active: false,
      })),
    });
    const { b, store, history } = setup();
    const bus = browserEventBus(liveStatus(["tab-1", "tab-2"]));
    store.dispatch(subscribeToBus(browserStatusInterest, () => undefined));
    bus.start(store);
    await waitFor(() =>
      expect(selectProjectBrowserStatus(store.getState())?.tabs).toHaveLength(
        2,
      ),
    );
    const controls = bus.controls.length;
    agentWindow(store, b, "tab-1", "tab-2");
    openRuntime(store, history, ["tab-1", "tab-2", "tab-9"]);
    emit(store, history, activity(b, "tab-2", "start"));
    emit(store, history, activity(b, "tab-9", "tab"));
    expect(windowOf(store, b)?.activeTabId).toBe("tab-9");
    act(() => bus.status(liveStatus(["tab-1", "tab-2", "tab-9"])));
    await waitFor(() =>
      expect(selectProjectBrowserStatus(store.getState())?.tabs).toHaveLength(
        3,
      ),
    );
    expect(windowOf(store, b)).toMatchObject({
      tabIds: ["tab-1", "tab-2", "tab-9"],
      activeTabId: "tab-9",
    });
    emit(store, history, activity(b, "tab-1", "tab"));
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(windowOf(store, b)?.activeTabId).toBe("tab-1");
    expect(selectBrowserViewOwners(store.getState())).toMatchObject({
      "tab-9": b,
    });
    expect(bus.controls.slice(controls)).toEqual([]);
  });

  it("acts once per batch and tab: later steps never pull the user back", () => {
    const { b, store, history } = setup();
    agentWindow(store, b, "tab-1", "tab-2", "tab-3");
    openRuntime(store, history, ["tab-1", "tab-2", "tab-3"]);
    emit(store, history, activity(b, "tab-2", "start"));
    act(() => {
      store.dispatch(
        insertBrowserTab({ chatId: b, tabId: "tab-1", activate: true }),
      );
    });
    emit(store, history, activity(b, "tab-2", "step"));
    emit(store, history, activity(b, "tab-2", "step"));
    expect(windowOf(store, b)?.activeTabId).toBe("tab-1");
    emit(store, history, activity(b, "tab-3", "tab"));
    expect(windowOf(store, b)?.activeTabId).toBe("tab-3");
    emit(store, history, activity(b, "tab-2", "tab"));
    expect(windowOf(store, b)?.activeTabId).toBe("tab-2");
  });

  it("follows every move of a batch that starts and ends inside one event batch", () => {
    const { b, store, history } = setup();
    agentWindow(store, b, "tab-1", "tab-2", "tab-3");
    openRuntime(store, history, ["tab-1", "tab-2", "tab-3"]);
    emit(
      store,
      history,
      activity(b, "tab-2", "start"),
      activity(b, "tab-3", "tab"),
      activity(b, "tab-3", "end"),
    );
    expect(windowOf(store, b)?.activeTabId).toBe("tab-3");
  });

  it("follows a batch that ends on a tab the window was not showing", () => {
    const { b, store, history } = setup();
    agentWindow(store, b, "tab-1", "tab-2");
    openRuntime(store, history, ["tab-1", "tab-2"]);
    emit(
      store,
      history,
      activity(b, "tab-2", "start"),
      activity(b, "tab-2", "end"),
    );
    expect(windowOf(store, b)?.activeTabId).toBe("tab-2");
  });

  it("does not act on old activity again when unrelated events arrive", () => {
    const { b, store, history } = setup();
    agentWindow(store, b, "tab-1", "tab-2");
    openRuntime(store, history, ["tab-1", "tab-2"]);
    emit(store, history, activity(b, "tab-2", "start"));
    expect(windowOf(store, b)?.activeTabId).toBe("tab-2");
    act(() => {
      store.dispatch(
        insertBrowserTab({ chatId: b, tabId: "tab-1", activate: true }),
      );
    });
    emit(store, history, {
      type: "tab_updated",
      tab_id: "tab-2",
      patch: { title: "Renamed" },
    });
    expect(windowOf(store, b)?.activeTabId).toBe("tab-1");
  });

  it("starts again for the next batch on a tab it already visited", () => {
    const { b, store, history } = setup();
    agentWindow(store, b, "tab-1", "tab-2");
    openRuntime(store, history, ["tab-1", "tab-2"]);
    emit(
      store,
      history,
      activity(b, "tab-2", "start"),
      activity(b, "tab-2", "end"),
    );
    act(() => {
      store.dispatch(
        insertBrowserTab({ chatId: b, tabId: "tab-1", activate: true }),
      );
    });
    emit(store, history, activity(b, "tab-2", "start", { batch: "batch-2" }));
    expect(windowOf(store, b)?.activeTabId).toBe("tab-2");
  });

  it("leaves a window alone when its follow switch is off, but still shows the agent's new tab there", () => {
    const { b, store, history } = setup();
    act(() => {
      store.dispatch(showBrowserTabForChat({ chatId: b, tabId: "tab-1" }));
      store.dispatch(
        insertBrowserTab({ chatId: b, tabId: "tab-2", activate: false }),
      );
    });
    openRuntime(store, history, ["tab-1", "tab-2", "tab-3"]);
    emit(store, history, activity(b, "tab-2", "start"));
    expect(windowOf(store, b)?.activeTabId).toBe("tab-1");
    emit(store, history, activity(b, "tab-3", "tab"));
    expect(windowOf(store, b)?.tabIds).toEqual(["tab-1", "tab-2", "tab-3"]);
    expect(windowOf(store, b)?.activeTabId).toBe("tab-1");
  });

  it("honours an explicit switch-off of a window the agent opened", () => {
    const { b, store, history } = setup();
    agentWindow(store, b, "tab-1", "tab-2", "tab-3");
    openRuntime(store, history, ["tab-1", "tab-2", "tab-3"]);
    emit(store, history, activity(b, "tab-2", "start"));
    expect(windowOf(store, b)?.activeTabId).toBe("tab-2");
    const leafId = windowOf(store, b)?.leafId ?? "";
    act(() => {
      store.dispatch(followAgentSet({ leafId, enabled: false }));
    });
    emit(store, history, activity(b, "tab-3", "tab"));
    expect(windowOf(store, b)?.activeTabId).toBe("tab-2");
  });

  it("does not steal a tab that another visible chat is showing", () => {
    const { a, b, store, history } = setup();
    agentWindow(store, a, "tab-1", "tab-2");
    agentWindow(store, b, "tab-9");
    openRuntime(store, history, ["tab-1", "tab-2", "tab-9"]);
    expect(store.getState().workspace.activeTabId).toBe(`chat:${b}`);
    emit(store, history, activity(a, "tab-2", "start"));
    expect(windowOf(store, a)?.activeTabId).toBe("tab-2");
    emit(store, history, activity(a, "tab-9", "start", { batch: "batch-2" }));
    expect(selectBrowserViewOwners(store.getState())["tab-9"]).toBe(b);
    expect(windowOf(store, a)?.tabIds).toEqual(["tab-1", "tab-2"]);
    expect(windowOf(store, a)?.activeTabId).toBe("tab-2");
  });

  it("follows a subagent that shares the window chat as its root, and only that window", () => {
    const { a, b, store, history } = setup();
    agentWindow(store, a, "tab-1", "tab-2");
    agentWindow(store, b, "tab-3", "tab-4");
    openRuntime(store, history, ["tab-1", "tab-2", "tab-3", "tab-4"]);
    emit(store, history, activity("subagent-1", "tab-4", "start", { root: b }));
    expect(windowOf(store, b)?.activeTabId).toBe("tab-4");
    expect(windowOf(store, a)?.activeTabId).toBe("tab-1");
  });

  it("never shows a tab that is closed in the same dispatch", () => {
    const { b, store, history } = setup();
    agentWindow(store, b, "tab-1", "tab-2");
    openRuntime(store, history, ["tab-1", "tab-2"]);
    const placements = recordPlacements(store);
    emit(store, history, activity(b, "tab-2", "tab"), {
      type: "tab_closed",
      tab_id: "tab-2",
      reason: "agent",
    });
    expect(placements).toEqual([]);
    expect(store.getState().browserViews.awaitingTabs).toEqual({});
    expect(windowOf(store, b)?.tabIds).toEqual(["tab-1"]);
    expect(windowOf(store, b)?.activeTabId).toBe("tab-1");
  });

  it("never shows a tab that was already closed when the agent's move arrives", () => {
    const { b, store, history } = setup();
    agentWindow(store, b, "tab-1");
    openRuntime(store, history, ["tab-1", "tab-2"]);
    emit(store, history, {
      type: "tab_closed",
      tab_id: "tab-2",
      reason: "agent",
    });
    const placements = recordPlacements(store);
    emit(store, history, activity(b, "tab-2", "tab"));
    expect(placements).toEqual([]);
    expect(windowOf(store, b)?.tabIds).toEqual(["tab-1"]);
  });

  it("leaves a user-created window alone for a subagent of its chat as well", () => {
    const { b, store, history } = setup();
    act(() => {
      store.dispatch(showBrowserTabForChat({ chatId: b, tabId: "tab-3" }));
      store.dispatch(
        insertBrowserTab({ chatId: b, tabId: "tab-4", activate: false }),
      );
    });
    openRuntime(store, history, ["tab-3", "tab-4", "tab-5"]);
    emit(
      store,
      history,
      activity("subagent-1", "tab-4", "start", { root: b }),
      activity("subagent-1", "tab-5", "tab", { root: b }),
    );
    expect(windowOf(store, b)?.tabIds).toEqual(["tab-3", "tab-4", "tab-5"]);
    expect(windowOf(store, b)?.activeTabId).toBe("tab-3");
  });

  it("does not act on activity of a runtime that is being replaced in the same event batch", () => {
    const { b, store, history } = setup();
    agentWindow(store, b, "tab-1", "tab-2");
    openRuntime(store, history, ["tab-1", "tab-2"]);
    emit(store, history, activity(b, "tab-2", "start"), {
      type: "runtime_changed",
      new_runtime_id: "runtime-b",
    });
    expect(store.getState().browserShell.resync).toBe(true);
    expect(windowOf(store, b)?.activeTabId).toBe("tab-1");
  });

  it("shows an unseen tab in the window of the chat that acts, and a shown tab in the window that holds it", () => {
    const { a, b, store, history } = setup();
    agentWindow(store, a, "tab-1", "tab-2");
    agentWindow(store, b, "tab-3", "tab-4");
    openRuntime(store, history, [
      "tab-1",
      "tab-2",
      "tab-3",
      "tab-4",
      "tab-8",
      "tab-9",
    ]);
    emit(
      store,
      history,
      activity(b, "tab-9", "start", { root: a, batch: "batch-b" }),
    );
    emit(
      store,
      history,
      activity(a, "tab-8", "start", { root: b, batch: "batch-a" }),
    );
    expect(windowOf(store, b)?.tabIds).toEqual(["tab-3", "tab-4", "tab-9"]);
    expect(windowOf(store, b)?.activeTabId).toBe("tab-9");
    expect(windowOf(store, a)?.tabIds).toEqual(["tab-1", "tab-2", "tab-8"]);
    expect(windowOf(store, a)?.activeTabId).toBe("tab-8");
    emit(
      store,
      history,
      activity(b, "tab-2", "tab", { root: a, batch: "batch-b" }),
    );
    expect(windowOf(store, a)?.activeTabId).toBe("tab-2");
    expect(windowOf(store, b)?.activeTabId).toBe("tab-9");
  });

  it("opens a window, with following on, for an open chat that has none", () => {
    const { b, store, history } = setup();
    openRuntime(store, history, ["tab-5"]);
    expect(windowOf(store, b)).toBeUndefined();
    emit(store, history, activity(b, "tab-5", "start"));
    expect(windowOf(store, b)?.tabIds).toEqual(["tab-5"]);
    expect(followOf(store, b)?.enabled).toBe(true);
  });

  it("opens the window of the root chat for a subagent that is not open itself", () => {
    const { b, store, history } = setup();
    openRuntime(store, history, ["tab-5"]);
    emit(store, history, activity("subagent-1", "tab-5", "start", { root: b }));
    expect(windowOf(store, b)?.tabIds).toEqual(["tab-5"]);
  });

  it("ignores chats that are not open in this workspace", () => {
    const { b, store, history } = setup();
    openRuntime(store, history, ["tab-5", "tab-6"]);
    emit(store, history, activity(b, "tab-5", "start"));
    emit(
      store,
      history,
      activity("stranger", "tab-6", "start", { batch: "x" }),
    );
    expect(
      selectBrowserWindows(store.getState()).map((window) => window.tabIds),
    ).toEqual([["tab-5"]]);
  });
});

describe("follow the agent: accepted events in order", () => {
  it("applies every start and tab of one dispatch, in order", () => {
    const { b, store, history } = setup();
    agentWindow(store, b, "tab-1", "tab-2", "tab-3");
    openRuntime(store, history, ["tab-1", "tab-2", "tab-3"]);
    const visited = trackActive(store, b);
    emit(
      store,
      history,
      activity(b, "tab-2", "start"),
      activity(b, "tab-3", "tab"),
      activity(b, "tab-2", "tab"),
      activity(b, "tab-3", "tab"),
    );
    visited.stop();
    expect(visited.trace).toEqual(["tab-2", "tab-3", "tab-2", "tab-3"]);
  });

  it("never activates on an end, even when it is all the driver sees", () => {
    const { b, store, history } = setup();
    agentWindow(store, b, "tab-1", "tab-2");
    openRuntime(store, history, ["tab-1", "tab-2"]);
    emit(store, history, activity(b, "tab-2", "end"));
    expect(windowOf(store, b)?.activeTabId).toBe("tab-1");
    emit(store, history, activity(b, "tab-2", "start", { batch: "batch-2" }));
    expect(windowOf(store, b)?.activeTabId).toBe("tab-2");
  });

  it("never activates on a step, even for a batch whose start it never saw", () => {
    const { b, store, history } = setup();
    agentWindow(store, b, "tab-1", "tab-2");
    openRuntime(store, history, ["tab-1", "tab-2"]);
    emit(store, history, activity(b, "tab-2", "step"));
    expect(windowOf(store, b)?.activeTabId).toBe("tab-1");
    emit(store, history, activity(b, "tab-2", "tab"));
    expect(windowOf(store, b)?.activeTabId).toBe("tab-2");
  });

  it("leaves the user where they moved when the batch ends", () => {
    const { b, store, history } = setup();
    agentWindow(store, b, "tab-1", "tab-2");
    openRuntime(store, history, ["tab-1", "tab-2"]);
    emit(store, history, activity(b, "tab-2", "start"));
    act(() => {
      store.dispatch(
        insertBrowserTab({ chatId: b, tabId: "tab-1", activate: true }),
      );
    });
    emit(store, history, activity(b, "tab-2", "end"));
    expect(windowOf(store, b)?.activeTabId).toBe("tab-1");
  });

  it("acts on an activity once its tab is created, when the batch is still there", () => {
    const { b, store, history } = setup();
    agentWindow(store, b, "tab-1");
    openRuntime(store, history, ["tab-1"]);
    emit(store, history, activity(b, "tab-9", "start"));
    expect(windowOf(store, b)?.tabIds).toEqual(["tab-1"]);
    emit(store, history, {
      type: "tab_created",
      tab: shellTab("tab-9", { initiator: "agent" }),
      opener_tab_id: null,
      disposition: "foreground",
      initiator: "agent",
    });
    expect(windowOf(store, b)?.tabIds).toEqual(["tab-1", "tab-9"]);
    expect(windowOf(store, b)?.activeTabId).toBe("tab-9");
  });

  it("forgets an activity for a tab that was not there once the batch moved on or ended", () => {
    const { b, store, history } = setup();
    agentWindow(store, b, "tab-1", "tab-2");
    openRuntime(store, history, ["tab-1", "tab-2"]);
    emit(store, history, activity(b, "tab-9", "start", { batch: "moved" }));
    emit(store, history, activity(b, "tab-2", "tab", { batch: "moved" }));
    emit(store, history, activity(b, "tab-8", "start", { batch: "ended" }));
    emit(store, history, activity(b, "tab-8", "end", { batch: "ended" }));
    for (const tabId of ["tab-8", "tab-9"])
      emit(store, history, {
        type: "tab_created",
        tab: shellTab(tabId, { initiator: "agent" }),
        opener_tab_id: null,
        disposition: "foreground",
        initiator: "agent",
      });
    expect(windowOf(store, b)?.tabIds).toEqual(["tab-1", "tab-2"]);
    expect(windowOf(store, b)?.activeTabId).toBe("tab-2");
  });
});

describe("follow the agent: the window the tab lands in", () => {
  it("uses the follow switch of the focused window, not of the first one", () => {
    const { b, store, history } = setup();
    const { left, right } = twoWindows(store, b);
    openRuntime(store, history, ["tab-1", "tab-2", "tab-9"]);
    act(() => {
      store.dispatch(followAgentSet({ leafId: left, enabled: true }));
      store.dispatch(followAgentSet({ leafId: right, enabled: false }));
      store.dispatch(focusPane({ tabId: `chat:${b}`, leafId: right }));
    });
    emit(store, history, activity(b, "tab-9", "start"));
    expect(windowOfTab(store, "tab-9")?.leafId).toBe(right);
    expect(windowOfTab(store, "tab-2")?.activeTabId).toBe("tab-2");
    expect(windowOfTab(store, "tab-1")?.tabIds).toEqual(["tab-1"]);
  });

  it("activates in the focused window when that one follows and the first does not", () => {
    const { b, store, history } = setup();
    const { left, right } = twoWindows(store, b);
    openRuntime(store, history, ["tab-1", "tab-2", "tab-9"]);
    act(() => {
      store.dispatch(followAgentSet({ leafId: left, enabled: false }));
      store.dispatch(followAgentSet({ leafId: right, enabled: true }));
      store.dispatch(focusPane({ tabId: `chat:${b}`, leafId: right }));
    });
    emit(store, history, activity(b, "tab-9", "start"));
    expect(windowOfTab(store, "tab-9")?.leafId).toBe(right);
    expect(windowOfTab(store, "tab-9")?.activeTabId).toBe("tab-9");
    expect(windowOfTab(store, "tab-1")?.activeTabId).toBe("tab-1");
  });

  it("evaluates the last focused window when the focus is back on the chat", () => {
    const { b, store, history } = setup();
    const { left, right } = twoWindows(store, b);
    openRuntime(store, history, ["tab-1", "tab-2", "tab-9"]);
    act(() => {
      store.dispatch(followAgentSet({ leafId: left, enabled: true }));
      store.dispatch(followAgentSet({ leafId: right, enabled: false }));
      store.dispatch(focusPane({ tabId: `chat:${b}`, leafId: right }));
      store.dispatch(
        focusPane({ tabId: `chat:${b}`, leafId: chatLeafId(store, b) }),
      );
    });
    emit(store, history, activity(b, "tab-9", "start"));
    expect(windowOfTab(store, "tab-9")?.leafId).toBe(right);
    expect(windowOfTab(store, "tab-2")?.activeTabId).toBe("tab-2");
    expect(windowOfTab(store, "tab-1")?.tabIds).toEqual(["tab-1"]);
  });

  it("activates in the last focused window when it follows and the focus is back on the chat", () => {
    const { b, store, history } = setup();
    const { left, right } = twoWindows(store, b);
    openRuntime(store, history, ["tab-1", "tab-2", "tab-9"]);
    act(() => {
      store.dispatch(followAgentSet({ leafId: left, enabled: false }));
      store.dispatch(followAgentSet({ leafId: right, enabled: true }));
      store.dispatch(focusPane({ tabId: `chat:${b}`, leafId: right }));
      store.dispatch(
        focusPane({ tabId: `chat:${b}`, leafId: chatLeafId(store, b) }),
      );
    });
    emit(store, history, activity(b, "tab-9", "start"));
    expect(windowOfTab(store, "tab-9")?.leafId).toBe(right);
    expect(windowOfTab(store, "tab-9")?.activeTabId).toBe("tab-9");
    expect(windowOfTab(store, "tab-1")?.activeTabId).toBe("tab-1");
  });

  it.each([
    ["inactive", false],
    ["active", true],
  ])(
    "inserts into the very window whose switch it evaluated, as an %s tab",
    (_kind, follows) => {
      const { b, store, history } = setup();
      const { left, right } = twoWindows(store, b);
      openRuntime(store, history, ["tab-1", "tab-2", "tab-9"]);
      act(() => {
        store.dispatch(followAgentSet({ leafId: left, enabled: !follows }));
        store.dispatch(followAgentSet({ leafId: right, enabled: follows }));
        store.dispatch(focusPane({ tabId: `chat:${b}`, leafId: right }));
      });
      const placements = recordPlacements(store);
      emit(store, history, activity(b, "tab-9", "start"));
      expect(placements).toEqual([{ tabId: "tab-9", leafId: right }]);
    },
  );

  it("acts in the window that already holds the tab, whichever window has focus", () => {
    const { b, store, history } = setup();
    const { left, right } = twoWindows(store, b);
    act(() => {
      store.dispatch(
        insertBrowserTab({
          chatId: b,
          tabId: "tab-3",
          afterTabId: "tab-1",
          activate: false,
        }),
      );
    });
    openRuntime(store, history, ["tab-1", "tab-2", "tab-3"]);
    act(() => {
      store.dispatch(followAgentSet({ leafId: left, enabled: true }));
      store.dispatch(followAgentSet({ leafId: right, enabled: false }));
      store.dispatch(focusPane({ tabId: `chat:${b}`, leafId: right }));
    });
    expect(windowOfTab(store, "tab-3")?.leafId).toBe(left);
    expect(windowOfTab(store, "tab-3")?.activeTabId).toBe("tab-1");
    emit(store, history, activity(b, "tab-3", "start"));
    expect(windowOfTab(store, "tab-3")?.activeTabId).toBe("tab-3");
    expect(windowOfTab(store, "tab-2")?.activeTabId).toBe("tab-2");
  });
});

describe("follow the agent: tabs the agent creates", () => {
  function windowWith(
    store: AppStore,
    chatId: string,
    state: "follows" | "off" | "paused",
  ) {
    act(() => {
      if (state === "off")
        store.dispatch(showBrowserTabForChat({ chatId, tabId: "tab-1" }));
      else
        store.dispatch(
          showBrowserTabForChat({ chatId, tabId: "tab-1", automatic: true }),
        );
      if (state === "paused")
        store.dispatch(
          followAgentPaused({
            leafId: windowOf(store, chatId)?.leafId ?? "",
            until_ms: NOW + FOLLOW_PAUSE_MS,
          }),
        );
    });
  }

  const expected = {
    follows: { tabIds: ["tab-1", "tab-9"], active: "tab-9" },
    off: { tabIds: ["tab-1", "tab-9"], active: "tab-1" },
    paused: { tabIds: ["tab-1", "tab-9"], active: "tab-1" },
  } as const;

  describe.each(["follows", "off", "paused"] as const)(
    "in a window that %s",
    (state) => {
      it("handles the creation first and the activity second", () => {
        const { b, store, history } = setup();
        windowWith(store, b, state);
        openRuntime(store, history, ["tab-1", "tab-9"]);
        emit(store, history, created("tab-9", "tab-1"));
        expect(windowOf(store, b)?.tabIds).toEqual(["tab-1", "tab-9"]);
        expect(windowOf(store, b)?.activeTabId).toBe("tab-1");
        emit(store, history, activity(b, "tab-9", "tab"));
        expect(windowOf(store, b)?.tabIds).toEqual(expected[state].tabIds);
        expect(windowOf(store, b)?.activeTabId).toBe(expected[state].active);
      });

      it("handles both in one dispatch", () => {
        const { b, store, history } = setup();
        windowWith(store, b, state);
        openRuntime(store, history, ["tab-1", "tab-9"]);
        emit(
          store,
          history,
          created("tab-9", "tab-1"),
          activity(b, "tab-9", "tab"),
        );
        expect(windowOf(store, b)?.tabIds).toEqual(expected[state].tabIds);
        expect(windowOf(store, b)?.activeTabId).toBe(expected[state].active);
      });

      it("handles the activity first and the creation second", () => {
        const { b, store, history } = setup();
        windowWith(store, b, state);
        openRuntime(store, history, ["tab-1"]);
        emit(store, history, activity(b, "tab-9", "tab"));
        expect(windowOf(store, b)?.tabIds).toEqual(["tab-1"]);
        emit(store, history, created("tab-9", "tab-1"));
        expect(windowOf(store, b)?.tabIds).toEqual(expected[state].tabIds);
        expect(windowOf(store, b)?.activeTabId).toBe(expected[state].active);
      });
    },
  );
});

describe("follow the agent: pause on user input", () => {
  it("shows no switch during the pause, and acts on the next move once it has passed", () => {
    const { b, store, history } = setup();
    agentWindow(store, b, "tab-1", "tab-2", "tab-3");
    openRuntime(store, history, ["tab-1", "tab-2", "tab-3"]);
    const leafId = windowOf(store, b)?.leafId ?? "";
    act(() => {
      store.dispatch(
        followAgentPaused({ leafId, until_ms: NOW + FOLLOW_PAUSE_MS }),
      );
    });
    vi.setSystemTime(NOW + FOLLOW_PAUSE_MS - 1);
    emit(store, history, activity(b, "tab-2", "start"));
    expect(windowOf(store, b)?.activeTabId).toBe("tab-1");
    vi.setSystemTime(NOW + FOLLOW_PAUSE_MS + 1);
    emit(store, history, activity(b, "tab-3", "tab"));
    expect(windowOf(store, b)?.activeTabId).toBe("tab-3");
  });

  it("keeps the agent's tab in the strip while the switch is paused", () => {
    const { b, store, history } = setup();
    agentWindow(store, b, "tab-1");
    openRuntime(store, history, ["tab-1", "tab-2"]);
    const leafId = windowOf(store, b)?.leafId ?? "";
    act(() => {
      store.dispatch(
        followAgentPaused({ leafId, until_ms: NOW + FOLLOW_PAUSE_MS }),
      );
    });
    emit(store, history, activity(b, "tab-2", "start"));
    expect(windowOf(store, b)?.tabIds).toEqual(["tab-1", "tab-2"]);
    expect(windowOf(store, b)?.activeTabId).toBe("tab-1");
  });
});

describe("follow default per window origin", () => {
  it("turns following on for a window the agent opened and leaves a user-created window off", () => {
    const { a, b, store } = setup();
    act(() => {
      store.dispatch(
        showBrowserTabForChat({ chatId: b, tabId: "tab-1", automatic: true }),
      );
      store.dispatch(showBrowserTabForChat({ chatId: a, tabId: "tab-2" }));
    });
    expect(followOf(store, b)?.enabled).toBe(true);
    expect(followOf(store, a)?.enabled ?? false).toBe(false);
  });

  it("applies the same rule to windows created through insertBrowserTab", () => {
    const { a, b, store } = setup();
    act(() => {
      store.dispatch(
        insertBrowserTab({
          chatId: b,
          tabId: "tab-1",
          activate: true,
          automatic: true,
        }),
      );
      store.dispatch(
        insertBrowserTab({ chatId: a, tabId: "tab-2", activate: true }),
      );
    });
    expect(followOf(store, b)?.enabled).toBe(true);
    expect(followOf(store, a)?.enabled ?? false).toBe(false);
  });

  it("does not switch a user-created window on when the agent adds a tab to it", () => {
    const { a, b, store } = setup();
    act(() => {
      store.dispatch(
        showBrowserTabForChat({ chatId: a, tabId: "tab-3", automatic: true }),
      );
      store.dispatch(showBrowserTabForChat({ chatId: b, tabId: "tab-1" }));
      store.dispatch(
        showBrowserTabForChat({ chatId: b, tabId: "tab-2", automatic: true }),
      );
    });
    expect(followOf(store, a)?.enabled).toBe(true);
    expect(followOf(store, b)?.enabled ?? false).toBe(false);
  });

  it("keeps the user's choice when the agent adds another tab to an agent window", () => {
    const { b, store } = setup();
    agentWindow(store, b, "tab-1");
    const leafId = windowOf(store, b)?.leafId ?? "";
    expect(selectFollowAgent(store.getState(), leafId)?.enabled).toBe(true);
    act(() => {
      store.dispatch(followAgentSet({ leafId, enabled: false }));
      store.dispatch(
        showBrowserTabForChat({ chatId: b, tabId: "tab-2", automatic: true }),
      );
    });
    expect(selectFollowAgent(store.getState(), leafId)?.enabled).toBe(false);
  });

  it("forgets a window's choice when it closes, so a window re-created later starts from its own origin", () => {
    const { b, store } = setup();
    agentWindow(store, b, "tab-1");
    const leafId = windowOf(store, b)?.leafId ?? "";
    expect(selectFollowAgent(store.getState(), leafId)?.enabled).toBe(true);
    act(() => {
      store.dispatch(closeTab("browser:tab-1"));
    });
    expect(windowOf(store, b)).toBeUndefined();
    expect(selectFollowAgent(store.getState(), leafId)).toBeUndefined();
    act(() => {
      store.dispatch(showBrowserTabForChat({ chatId: b, tabId: "tab-2" }));
    });
    expect(windowOf(store, b)?.leafId).toBe(leafId);
    expect(followOf(store, b)?.enabled ?? false).toBe(false);
  });
});
