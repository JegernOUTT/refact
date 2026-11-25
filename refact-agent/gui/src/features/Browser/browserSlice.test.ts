/* eslint-disable @typescript-eslint/no-non-null-assertion */
import { http, HttpResponse } from "msw";
import { waitFor } from "@testing-library/react";
import { browserEventBus } from "../../__fixtures__/browserEventBus";
import { describe, test, expect } from "vitest";
import { setUpStore } from "../../app/store";
import {
  browserApi,
  type ProjectBrowserInputHealth,
  type ProjectBrowserStatus,
  type ProjectBrowserTab,
} from "../../services/refact/browser";
import { subscribeToBus } from "../../services/refact/eventBus/store";
import {
  browserStatusInterest,
  selectBrowserStatusProjection,
} from "./browserViews";
import { server } from "../../utils/mockServer";
import {
  browserSlice,
  selectProjectTabInput,
  setBrowserRuntime,
  updateBrowserStatus,
  updateBrowserFrame,
  removeBrowserRuntime,
  setPickerActive,
  toggleAttachScreenshotOnSend,
  setBrowserNotification,
  markBrowserDetached,
  markBrowserClosed,
  shiftPendingToolbarAction,
  openBrowserUi,
  closeBrowserUi,
  type BrowserState,
  type BrowserRuntime,
  type BrowserFrame,
} from "./browserSlice";
import { applyChatEvent } from "../Chat/Thread/actions";
import type { ChatEventEnvelope } from "../../services/refact/chatSubscription";

const reducer = browserSlice.reducer;

function makeRuntime(overrides?: Partial<BrowserRuntime>): BrowserRuntime {
  return {
    runtime_id: "rt-1",
    connected: true,
    active_tab: null,
    url: null,
    title: null,
    tabs: [],
    latest_frame: null,
    picker_active: false,
    annotate_active: false,
    attach_screenshot_on_send: false,
    timeline: [],
    timeline_open: false,
    timeline_filter_source: "all",
    timeline_filter_type: null,
    notification: null,
    oversize_info: null,
    pending_toolbar_actions: [],
    ...overrides,
  };
}

function stateWith(
  chatId: string,
  runtime: BrowserRuntime,
  uiOpen = true,
): BrowserState {
  return {
    runtimes: { [chatId]: runtime },
    browserUiOpen: uiOpen ? { [chatId]: true } : {},
  };
}

describe("browserSlice", () => {
  test("initial state has empty runtimes", () => {
    const state = reducer(undefined, { type: "@@INIT" });
    expect(state.runtimes).toEqual({});
  });

  test("setBrowserRuntime adds a runtime", () => {
    const runtime = makeRuntime();
    const state = reducer(
      undefined,
      setBrowserRuntime({ chatId: "chat-1", runtime }),
    );
    expect(state.runtimes["chat-1"]).toEqual(runtime);
  });

  test("setBrowserRuntime replaces existing runtime", () => {
    const initial = stateWith("chat-1", makeRuntime({ url: "old" }));
    const newRuntime = makeRuntime({ url: "new" });
    const state = reducer(
      initial,
      setBrowserRuntime({ chatId: "chat-1", runtime: newRuntime }),
    );
    const rt = state.runtimes["chat-1"];
    expect(rt).toBeDefined();
    expect(rt!.url).toBe("new");
  });

  test("updateBrowserStatus updates connected and url", () => {
    const initial = stateWith("chat-1", makeRuntime());
    const state = reducer(
      initial,
      updateBrowserStatus({
        chatId: "chat-1",
        connected: false,
        url: "https://example.com",
        title: "Example",
      }),
    );
    const rt = state.runtimes["chat-1"];
    expect(rt).toBeDefined();
    expect(rt!.connected).toBe(false);
    expect(rt!.url).toBe("https://example.com");
    expect(rt!.title).toBe("Example");
  });

  test("updateBrowserStatus does nothing for missing chatId", () => {
    const initial: BrowserState = { runtimes: {}, browserUiOpen: {} };
    const state = reducer(
      initial,
      updateBrowserStatus({ chatId: "missing", connected: true }),
    );
    expect(state.runtimes).toEqual({});
  });

  test("updateBrowserFrame sets latest frame", () => {
    const initial = stateWith("chat-1", makeRuntime());
    const frame: BrowserFrame = {
      mime: "image/png",
      data: "base64data",
      diff_boxes: [{ x: 0, y: 0, width: 100, height: 100 }],
    };
    const state = reducer(
      initial,
      updateBrowserFrame({ chatId: "chat-1", frame }),
    );
    const rt = state.runtimes["chat-1"];
    expect(rt).toBeDefined();
    expect(rt!.latest_frame).toEqual(frame);
  });

  test("removeBrowserRuntime removes a runtime", () => {
    const initial = stateWith("chat-1", makeRuntime());
    const state = reducer(initial, removeBrowserRuntime({ chatId: "chat-1" }));
    expect(state.runtimes["chat-1"]).toBeUndefined();
  });

  test("removeBrowserRuntime preserves other runtimes", () => {
    const initial: BrowserState = {
      runtimes: {
        "chat-1": makeRuntime({ runtime_id: "rt-1" }),
        "chat-2": makeRuntime({ runtime_id: "rt-2" }),
      },
      browserUiOpen: {},
    };
    const state = reducer(initial, removeBrowserRuntime({ chatId: "chat-1" }));
    expect(state.runtimes["chat-1"]).toBeUndefined();
    const rt2 = state.runtimes["chat-2"];
    expect(rt2).toBeDefined();
    expect(rt2!.runtime_id).toBe("rt-2");
  });

  test("setPickerActive sets picker state", () => {
    const initial = stateWith("chat-1", makeRuntime());
    const state = reducer(
      initial,
      setPickerActive({ chatId: "chat-1", active: true }),
    );
    const rt = state.runtimes["chat-1"];
    expect(rt).toBeDefined();
    expect(rt!.picker_active).toBe(true);
  });

  test("toggleAttachScreenshotOnSend toggles the flag", () => {
    const initial = stateWith(
      "chat-1",
      makeRuntime({ attach_screenshot_on_send: false }),
    );
    const state1 = reducer(
      initial,
      toggleAttachScreenshotOnSend({ chatId: "chat-1" }),
    );
    const rt1 = state1.runtimes["chat-1"];
    expect(rt1).toBeDefined();
    expect(rt1!.attach_screenshot_on_send).toBe(true);

    const state2 = reducer(
      state1,
      toggleAttachScreenshotOnSend({ chatId: "chat-1" }),
    );
    const rt2 = state2.runtimes["chat-1"];
    expect(rt2).toBeDefined();
    expect(rt2!.attach_screenshot_on_send).toBe(false);
  });

  test("setBrowserNotification sets notification", () => {
    const initial = stateWith("chat-1", makeRuntime());
    const state = reducer(
      initial,
      setBrowserNotification({
        chatId: "chat-1",
        notification: { type: "attached", message: "Browser session attached" },
      }),
    );
    const rt = state.runtimes["chat-1"];
    expect(rt).toBeDefined();
    expect(rt!.notification).toEqual({
      type: "attached",
      message: "Browser session attached",
    });
  });

  test("setBrowserNotification clears notification with null", () => {
    const initial = stateWith(
      "chat-1",
      makeRuntime({
        notification: { type: "closed", message: "Closed" },
      }),
    );
    const state = reducer(
      initial,
      setBrowserNotification({ chatId: "chat-1", notification: null }),
    );
    const rt = state.runtimes["chat-1"];
    expect(rt).toBeDefined();
    expect(rt!.notification).toBeNull();
  });

  test("markBrowserDetached sets disconnected and notification", () => {
    const initial = stateWith("chat-1", makeRuntime({ connected: true }));
    const state = reducer(initial, markBrowserDetached({ chatId: "chat-1" }));
    const rt = state.runtimes["chat-1"];
    expect(rt).toBeDefined();
    expect(rt!.connected).toBe(false);
    expect(rt!.notification).toEqual({
      type: "detached",
      message: "Browser session detached",
    });
  });

  test("markBrowserClosed sets disconnected with reason", () => {
    const initial = stateWith("chat-1", makeRuntime({ connected: true }));
    const state = reducer(
      initial,
      markBrowserClosed({ chatId: "chat-1", reason: "timeout" }),
    );
    const rt = state.runtimes["chat-1"];
    expect(rt).toBeDefined();
    expect(rt!.connected).toBe(false);
    expect(rt!.notification).toEqual({
      type: "closed",
      message: "Browser closed: timeout",
    });
  });

  test("markBrowserDetached does nothing for missing chatId", () => {
    const initial: BrowserState = { runtimes: {}, browserUiOpen: {} };
    const state = reducer(initial, markBrowserDetached({ chatId: "missing" }));
    expect(state.runtimes).toEqual({});
  });

  test("browser_toolbar_action SSE event pushes to pending queue", () => {
    const initial = stateWith("chat-1", makeRuntime());
    const state = reducer(
      initial,
      applyChatEvent({
        chat_id: "chat-1",
        seq: "1",
        type: "browser_toolbar_action",
        action: "screenshot",
      }),
    );
    const rt = state.runtimes["chat-1"];
    expect(rt).toBeDefined();
    expect(rt!.pending_toolbar_actions).toEqual(["screenshot"]);
  });

  test("browser_timeline navigation resets annotate and picker overlays", () => {
    const initial = stateWith(
      "chat-1",
      makeRuntime({ annotate_active: true, picker_active: true }),
    );
    const state = reducer(
      initial,
      applyChatEvent({
        chat_id: "chat-1",
        seq: "1",
        type: "browser_timeline",
        events: [
          {
            timestamp: "00:00:01",
            source: "user",
            type: "navigation",
            summary: "navigate \u2192 https://example.com/next",
          },
        ],
      }),
    );
    const rt = state.runtimes["chat-1"];
    expect(rt).toBeDefined();
    expect(rt!.annotate_active).toBe(false);
    expect(rt!.picker_active).toBe(false);
    expect(rt!.timeline).toHaveLength(1);
  });

  test("browser_timeline without navigation keeps overlay state", () => {
    const initial = stateWith(
      "chat-1",
      makeRuntime({ annotate_active: true, picker_active: true }),
    );
    const state = reducer(
      initial,
      applyChatEvent({
        chat_id: "chat-1",
        seq: "1",
        type: "browser_timeline",
        events: [
          {
            timestamp: "00:00:01",
            source: "user",
            type: "click",
            summary: "click #button",
          },
        ],
      }),
    );
    const rt = state.runtimes["chat-1"];
    expect(rt).toBeDefined();
    expect(rt!.annotate_active).toBe(true);
    expect(rt!.picker_active).toBe(true);
  });

  test("browser_toolbar_action accepts pick_element", () => {
    const initial = stateWith("chat-1", makeRuntime());
    const state = reducer(
      initial,
      applyChatEvent({
        chat_id: "chat-1",
        seq: "1",
        type: "browser_toolbar_action",
        action: "pick_element",
      }),
    );
    const rt = state.runtimes["chat-1"];
    expect(rt).toBeDefined();
    expect(rt!.pending_toolbar_actions).toEqual(["pick_element"]);
  });

  test("browser_toolbar_action queues multiple actions", () => {
    const initial = stateWith("chat-1", makeRuntime());
    let state = reducer(
      initial,
      applyChatEvent({
        chat_id: "chat-1",
        seq: "1",
        type: "browser_toolbar_action",
        action: "screenshot",
      }),
    );
    state = reducer(
      state,
      applyChatEvent({
        chat_id: "chat-1",
        seq: "2",
        type: "browser_toolbar_action",
        action: "summarize",
      }),
    );
    const rt = state.runtimes["chat-1"];
    expect(rt).toBeDefined();
    expect(rt!.pending_toolbar_actions).toEqual(["screenshot", "summarize"]);
  });

  test("browser_toolbar_action ignores invalid action strings", () => {
    const initial = stateWith("chat-1", makeRuntime());
    const state = reducer(
      initial,
      applyChatEvent({
        chat_id: "chat-1",
        seq: "1",
        type: "browser_toolbar_action",
        action: "invalid_action",
      }),
    );
    const rt = state.runtimes["chat-1"];
    expect(rt).toBeDefined();
    expect(rt!.pending_toolbar_actions).toEqual([]);
  });

  test("browser_toolbar_action does nothing for missing runtime", () => {
    const initial: BrowserState = { runtimes: {}, browserUiOpen: {} };
    const state = reducer(
      initial,
      applyChatEvent({
        chat_id: "chat-1",
        seq: "1",
        type: "browser_toolbar_action",
        action: "screenshot",
      }),
    );
    expect(state.runtimes["chat-1"]).toBeUndefined();
  });

  test("shiftPendingToolbarAction removes first item from queue", () => {
    const initial = stateWith(
      "chat-1",
      makeRuntime({
        pending_toolbar_actions: ["screenshot", "summarize", "curl"],
      }),
    );
    const state = reducer(
      initial,
      shiftPendingToolbarAction({ chatId: "chat-1" }),
    );
    const rt = state.runtimes["chat-1"];
    expect(rt).toBeDefined();
    expect(rt!.pending_toolbar_actions).toEqual(["summarize", "curl"]);
  });

  test("shiftPendingToolbarAction does nothing on empty queue", () => {
    const initial = stateWith("chat-1", makeRuntime());
    const state = reducer(
      initial,
      shiftPendingToolbarAction({ chatId: "chat-1" }),
    );
    const rt = state.runtimes["chat-1"];
    expect(rt).toBeDefined();
    expect(rt!.pending_toolbar_actions).toEqual([]);
  });

  test("openBrowserUi sets browserUiOpen true without creating runtime", () => {
    const state = reducer(undefined, openBrowserUi({ chatId: "chat-1" }));
    expect(state.browserUiOpen["chat-1"]).toBe(true);
    expect(state.runtimes["chat-1"]).toBeUndefined();
  });

  test("closeBrowserUi sets browserUiOpen false and clears runtime", () => {
    const initial: BrowserState = {
      runtimes: { "chat-1": makeRuntime() },
      browserUiOpen: { "chat-1": true },
    };
    const state = reducer(initial, closeBrowserUi({ chatId: "chat-1" }));
    expect(state.browserUiOpen["chat-1"]).toBe(false);
    expect(state.runtimes["chat-1"]).toBeUndefined();
  });

  test("browser_closed event closes UI and clears runtime", () => {
    const initial: BrowserState = {
      runtimes: { "chat-1": makeRuntime({ runtime_id: "rt-1" }) },
      browserUiOpen: { "chat-1": true },
    };
    const state = reducer(
      initial,
      applyChatEvent({
        chat_id: "chat-1",
        seq: "1",
        type: "browser_closed",
        runtime_id: "rt-1",
        reason: "user_closed",
      }),
    );
    expect(state.browserUiOpen["chat-1"]).toBe(false);
    expect(state.runtimes["chat-1"]).toBeUndefined();
  });

  test("SSE events are ignored when browserUiOpen is false", () => {
    const initial: BrowserState = {
      runtimes: {},
      browserUiOpen: {},
    };
    const state = reducer(
      initial,
      applyChatEvent({
        chat_id: "chat-1",
        seq: "1",
        type: "browser_status",
        connected: true,
        runtime_id: "rt-1",
      }),
    );
    expect(state.runtimes["chat-1"]).toBeUndefined();
  });

  test("browser_status does not recreate runtime after UI closed", () => {
    const initial: BrowserState = {
      runtimes: {},
      browserUiOpen: { "chat-1": false },
    };
    const state = reducer(
      initial,
      applyChatEvent({
        chat_id: "chat-1",
        seq: "1",
        type: "browser_status",
        connected: true,
        runtime_id: "rt-1",
      }),
    );
    expect(state.runtimes["chat-1"]).toBeUndefined();
  });
});

describe("browserSlice project input health", () => {
  const health = (
    revision: number,
    connection_epoch = 1,
  ): ProjectBrowserInputHealth => ({
    state: "ready",
    reason: null,
    pending_events: 0,
    oldest_pending_ms: null,
    revision,
    connection_epoch,
    last_error: null,
  });

  const tab = (
    tab_id: string,
    input: ProjectBrowserInputHealth,
  ): ProjectBrowserTab => ({
    tab_id,
    input,
    url: "about:blank",
    title: "",
    active: false,
    name: null,
    opened_by_chat: null,
    last_chat: null,
    last_used_ms: null,
  });

  function setup() {
    const store = setUpStore();
    const bus = browserEventBus();
    bus.start(store);
    store.dispatch(subscribeToBus(browserStatusInterest, () => undefined));
    return {
      store,
      input: (tabId = "tab-a", runtimeId = "rt-1") =>
        selectProjectTabInput(store.getState(), runtimeId, tabId),
      publish: async (overrides: Partial<ProjectBrowserStatus>) => {
        const previous = selectBrowserStatusProjection(store.getState());
        bus.status({
          project_id: "test-project",
          running: true,
          connected: true,
          busy: false,
          runtime_id: "rt-1",
          active_tab: null,
          new_tab_id: null,
          tabs: [],
          ...overrides,
        });
        await waitFor(() => {
          expect(
            selectBrowserStatusProjection(store.getState())?.frame,
          ).toBeDefined();
          expect(selectBrowserStatusProjection(store.getState())).not.toBe(
            previous,
          );
        });
      },
    };
  }

  test("merges health by connection epoch, then revision", async () => {
    const { input, publish } = setup();
    await publish({ tabs: [tab("tab-a", health(1))] });
    await publish({ tabs: [tab("tab-a", health(3))] });
    expect(input()?.health).toEqual(health(3));

    await publish({ tabs: [tab("tab-a", health(2))] });
    expect(input()?.health).toEqual(health(3));

    await publish({ tabs: [tab("tab-a", health(0, 2))] });
    expect(input()?.health).toEqual(health(0, 2));

    await publish({ tabs: [tab("tab-a", health(9))] });
    expect(input()?.health).toEqual(health(0, 2));
  });

  test("prunes omitted tabs on a connected non-busy status", async () => {
    const { input, publish } = setup();
    await publish({ tabs: [tab("tab-a", health(2)), tab("tab-b", health(1))] });
    expect(input("tab-b")?.health).toEqual(health(1));

    await publish({ tabs: [tab("tab-a", health(1))] });
    expect(input("tab-b")).toBeUndefined();
    expect(input()?.health).toEqual(health(2));
  });

  test("resets health for the same tab id under a new runtime id", async () => {
    const { input, publish } = setup();
    await publish({ tabs: [tab("tab-a", health(9, 2))] });
    expect(input()?.health).toEqual(health(9, 2));

    await publish({ runtime_id: "rt-2", tabs: [tab("tab-a", health(0))] });
    expect(input()).toBeUndefined();
    expect(input("tab-a", "rt-2")?.health).toEqual(health(0));
  });

  test("deletes project input when the browser stops running", async () => {
    const { input, publish, store } = setup();
    await publish({ tabs: [tab("tab-a", health(1))] });
    expect(input()?.health).toEqual(health(1));

    await publish({ running: false, connected: false, runtime_id: null });
    expect(store.getState().browser.projectInput).toBeUndefined();
  });

  test("merges disconnected statuses without dropping omitted tabs", async () => {
    const { input, publish } = setup();
    await publish({ tabs: [tab("tab-a", health(1)), tab("tab-b", health(1))] });
    const lost: ProjectBrowserInputHealth = {
      ...health(2),
      state: "unavailable",
      reason: "connection_lost",
    };

    await publish({ connected: false, tabs: [tab("tab-a", lost)] });
    expect(input()?.health).toEqual(lost);
    expect(input("tab-b")?.health).toEqual(health(1));
  });

  test("ignores health updates and tab omissions in a busy status", async () => {
    const { input, publish } = setup();
    await publish({ tabs: [tab("tab-a", health(1)), tab("tab-b", health(1))] });

    await publish({ busy: true, tabs: [tab("tab-a", health(2))] });
    expect(input()?.health).toEqual(health(1));
    expect(input("tab-b")?.health).toEqual(health(1));
  });

  test("latches a 410 for the current runtime before the first non-busy status", async () => {
    const { input, publish, store } = setup();
    server.use(
      http.post("*/v1/browser/project/input", () =>
        HttpResponse.json({ detail: "Tab closed" }, { status: 410 }),
      ),
    );
    await publish({ busy: true });
    const sendInput = (runtime_id: string) =>
      store.dispatch(
        browserApi.endpoints.projectBrowserInput.initiate({
          runtime_id,
          tab_id: "tab-a",
          kind: "text",
          text: "queued input",
        }),
      );

    await sendInput("rt-2");
    expect(input()).toBeUndefined();
    await sendInput("rt-1");
    expect(input()).toEqual({ closed: true });

    await publish({ tabs: [tab("tab-a", health(1))] });
    expect(input()).toEqual({ closed: true });
  });
});

describe("browserSlice snapshot reconcile", () => {
  type SnapshotBrowser = Extract<
    ChatEventEnvelope,
    { type: "snapshot" }
  >["browser"];

  function snapshotEvent(chatId: string, browser: SnapshotBrowser) {
    return applyChatEvent({
      chat_id: chatId,
      seq: "1",
      type: "snapshot",
      thread: { id: chatId },
      runtime: {},
      messages: [],
      background_agents: [],
      browser,
    } as unknown as ChatEventEnvelope);
  }

  test("creates a runtime from snapshot browser status when the panel is open", () => {
    let state = reducer(undefined, openBrowserUi({ chatId: "chat-snap" }));
    state = reducer(
      state,
      snapshotEvent("chat-snap", {
        runtime_id: "rt-1",
        connected: true,
        url: "https://example.com",
        title: "Example",
        active_tab: "tab-1",
        tabs: [
          { tab_id: "tab-1", url: "https://example.com", title: "Example" },
        ],
      }),
    );
    const rt = state.runtimes["chat-snap"];
    expect(rt?.runtime_id).toBe("rt-1");
    expect(rt?.connected).toBe(true);
    expect(rt?.url).toBe("https://example.com");
    expect(rt?.title).toBe("Example");
    expect(rt?.active_tab).toBe("tab-1");
    expect(rt?.tabs).toHaveLength(1);
  });

  test("does not create a runtime from snapshot when the panel is closed", () => {
    const state = reducer(
      undefined,
      snapshotEvent("chat-snap", { runtime_id: "rt-1", connected: true }),
    );
    expect(state.runtimes["chat-snap"]).toBeUndefined();
  });

  test("marks the runtime disconnected without closing it when a reconnect snapshot reports no browser", () => {
    let state = reducer(undefined, openBrowserUi({ chatId: "chat-snap" }));
    state = reducer(
      state,
      snapshotEvent("chat-snap", { runtime_id: "rt-1", connected: true }),
    );
    expect(state.runtimes["chat-snap"]?.connected).toBe(true);

    state = reducer(state, snapshotEvent("chat-snap", undefined));

    expect(state.runtimes["chat-snap"]?.runtime_id).toBe("rt-1");
    expect(state.runtimes["chat-snap"]?.connected).toBe(false);
    expect(state.browserUiOpen["chat-snap"]).toBe(true);
  });

  test("a later browser_status recovers the panel after an absent-browser snapshot", () => {
    let state = reducer(undefined, openBrowserUi({ chatId: "chat-snap" }));
    state = reducer(
      state,
      snapshotEvent("chat-snap", { runtime_id: "rt-1", connected: true }),
    );
    state = reducer(state, snapshotEvent("chat-snap", undefined));
    expect(state.runtimes["chat-snap"]?.connected).toBe(false);

    state = reducer(
      state,
      applyChatEvent({
        chat_id: "chat-snap",
        seq: "2",
        type: "browser_status",
        connected: true,
        runtime_id: "rt-1",
        url: "https://example.com",
      }),
    );

    expect(state.runtimes["chat-snap"]?.connected).toBe(true);
    expect(state.runtimes["chat-snap"]?.url).toBe("https://example.com");
  });

  test("rebuilds runtime state when the backend restarts the browser with a new runtime id", () => {
    let state = reducer(undefined, openBrowserUi({ chatId: "chat-snap" }));
    state = reducer(
      state,
      snapshotEvent("chat-snap", { runtime_id: "rt-1", connected: true }),
    );
    state = reducer(
      state,
      updateBrowserFrame({
        chatId: "chat-snap",
        frame: { mime: "image/jpeg", data: "stale", diff_boxes: [] },
      }),
    );
    expect(state.runtimes["chat-snap"]?.latest_frame?.data).toBe("stale");

    state = reducer(
      state,
      snapshotEvent("chat-snap", {
        runtime_id: "rt-2",
        connected: true,
        url: "https://new.example",
      }),
    );

    expect(state.runtimes["chat-snap"]?.runtime_id).toBe("rt-2");
    expect(state.runtimes["chat-snap"]?.url).toBe("https://new.example");
    expect(state.runtimes["chat-snap"]?.latest_frame).toBeNull();
  });
});
