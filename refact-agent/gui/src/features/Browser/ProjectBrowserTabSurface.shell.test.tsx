import { http, HttpResponse } from "msw";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { setUpStore } from "../../app/store";
import {
  browserEventBus,
  browserFrame,
  browserResourceKey,
  browserStatusKey,
  mockFrameDecoder,
} from "../../__fixtures__/browserEventBus";
import { server } from "../../utils/mockServer";
import {
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "../../utils/test-utils";
import { updateConfig } from "../Config/configSlice";
import { PaneSurfaceActivityProvider } from "../Workspace/PaneHeaderContext";
import { selectProjectTabInput } from "./browserSlice";
import { ProjectBrowserTabSurface } from "./ProjectBrowserTabSurface";
import {
  selectShellHealth,
  selectShellRuntimeId,
  selectShellTab,
} from "./shell/browserShellSlice";
import {
  fakeShellEventStream,
  shellHistory,
  shellTab,
} from "./shell/testUtils";

const tab = (tabId: string) => ({
  tab_id: tabId,
  url: `https://example.test/${tabId}`,
  title: `Example ${tabId}`,
  active: false,
  name: null,
  opened_by_chat: null,
  last_chat: null,
  last_used_ms: null,
});

const liveStatus = {
  project_id: "test-project",
  running: true,
  connected: true,
  runtime_id: "runtime-a",
  active_tab: "tab-a",
  tabs: [tab("tab-a"), tab("tab-b")],
};

const frameKey = (tabId: string) => browserResourceKey("browser.frame", tabId);

beforeEach(() => {
  mockFrameDecoder();
  server.use(
    http.post("*/v1/browser/project/resize", () =>
      HttpResponse.json({ applied: true }),
    ),
  );
  Object.defineProperty(HTMLElement.prototype, "clientWidth", {
    configurable: true,
    get: () => 800,
  });
  Object.defineProperty(HTMLElement.prototype, "clientHeight", {
    configurable: true,
    get: () => 400,
  });
});

afterEach(() => {
  Reflect.deleteProperty(HTMLElement.prototype, "clientWidth");
  Reflect.deleteProperty(HTMLElement.prototype, "clientHeight");
  vi.restoreAllMocks();
});

function engineStore() {
  const store = setUpStore();
  store.dispatch(
    updateConfig({ lspUrl: "http://engine.test", apiKey: "secret" }),
  );
  return store;
}

const surface = (tabId: string) => (
  <PaneSurfaceActivityProvider active>
    <ProjectBrowserTabSurface tabId={tabId} />
  </PaneSurfaceActivityProvider>
);

describe("Project browser tab surface shell events", () => {
  it("shares one event subscription between surfaces and closes it with the last one", async () => {
    const events = fakeShellEventStream();
    const bus = browserEventBus(liveStatus);
    const store = engineStore();
    bus.start(store);
    const first = render(surface("tab-a"), { store });
    const second = render(surface("tab-b"), { store });
    await waitFor(() => expect(events.requests).toHaveLength(1));
    expect(events.requests[0].body).toEqual({});
    await screen.findAllByRole("combobox", { name: "Address" });

    await waitFor(() => expect(bus.has(browserStatusKey)).toBe(true));
    events.send(
      shellHistory().snapshot([
        shellTab("tab-a", { title: "Live A" }),
        shellTab("tab-b"),
      ]),
    );
    await waitFor(() =>
      expect(
        selectShellTab(store.getState(), "runtime-a", "tab-a")?.title,
      ).toBe("Live A"),
    );
    expect(selectShellRuntimeId(store.getState())).toBe("runtime-a");
    expect(selectShellHealth(store.getState())).toBe("live");

    first.unmount();
    expect(events.requests[0].signal.aborted).toBe(false);
    second.unmount();
    expect(events.requests[0].signal.aborted).toBe(true);
    expect(events.requests).toHaveLength(1);
    expect(selectShellHealth(store.getState())).toBe("down");
  });

  it("does not subscribe without a usable engine endpoint", async () => {
    const events = fakeShellEventStream();
    render(surface("tab-a"));
    expect(
      await screen.findByRole("region", { name: "Browser tab" }),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("combobox", { name: "Address" }),
    ).not.toBeInTheDocument();
    expect(events.requests).toEqual([]);
  });
});

const WAITING = "Waiting for a fresh browser frame…";
const STALLED = "Page not responding to input";
const RESUME = "Paused - click to resume";

function setVisibility(value: DocumentVisibilityState) {
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    value,
  });
  fireEvent(document, new Event("visibilitychange"));
}

describe("Project browser tab surface notices and live frame budget", () => {
  afterEach(() => {
    Reflect.deleteProperty(document, "visibilityState");
  });

  it("hides the frame and input-stall notices while a page dialog is open", async () => {
    const stalled = {
      state: "stalled",
      reason: "ack_timeout",
      pending_events: 1,
      oldest_pending_ms: 1000,
      revision: 2,
      connection_epoch: 1,
      last_error: null,
    };
    const bus = browserEventBus({
      ...liveStatus,
      tabs: [tab("tab-a"), { ...tab("tab-b"), input: stalled }],
    });
    const events = fakeShellEventStream();
    const store = setUpStore();
    bus.start(store);
    render(surface("tab-b"), { store });
    await waitFor(() => expect(events.requests).toHaveLength(1));
    const key = frameKey("tab-b");
    await waitFor(() => expect(bus.has(key)).toBe(true));
    bus.frame(browserFrame());
    await screen.findByRole("img", { name: "Browser page" });
    const history = shellHistory();
    events.send(
      history.snapshot([shellTab("tab-a"), shellTab("tab-b")]),
      history.next({
        type: "dialog_opened",
        tab_id: "tab-b",
        dialog: {
          dialog_id: "dialog-1",
          kind: "alert",
          message: "Hello",
          default_prompt: "",
          frame_origin: "https://example.test",
          during_agent: false,
          opened_ms: 1,
        },
      }),
    );
    expect(await screen.findByRole("dialog")).toHaveTextContent("Hello");
    setVisibility("hidden");
    await waitFor(() => expect(bus.has(key)).toBe(false));
    setVisibility("visible");
    await waitFor(() => expect(bus.has(key)).toBe(true));
    await waitFor(() =>
      expect(
        selectProjectTabInput(store.getState(), "runtime-a", "tab-b")?.health
          ?.state,
      ).toBe("stalled"),
    );
    expect(screen.getByRole("img", { name: "Browser page" })).toBeVisible();
    expect(screen.queryByText(WAITING)).toBeNull();
    expect(screen.queryByText(STALLED)).toBeNull();

    events.send(
      history.next({
        type: "dialog_closed",
        tab_id: "tab-b",
        dialog_id: "dialog-1",
        by: "user",
      }),
    );
    expect(await screen.findByText(WAITING)).toBeInTheDocument();
    expect(screen.getByText(STALLED)).toBeInTheDocument();
  });

  it("keeps frame interest for two live tabs and resumes a paused pane by pausing the least recently used one", async () => {
    const tabIds = ["tab-a", "tab-b", "tab-c"];
    const bus = browserEventBus({ ...liveStatus, tabs: tabIds.map(tab) });
    for (const tab_id of tabIds) bus.frame(browserFrame({ tab_id }));
    const store = setUpStore();
    for (const tabId of tabIds) render(surface(tabId), { store });
    bus.start(store);
    const pane = (tabId: string) =>
      within(
        document.querySelector<HTMLElement>(
          `[data-browser-tab-id="${tabId}"]`,
        ) ?? document.body,
      );
    const live = () => tabIds.filter((tabId) => bus.has(frameKey(tabId)));
    await waitFor(() => expect(live()).toEqual(["tab-a", "tab-b"]));
    expect(pane("tab-c").getByRole("button", { name: RESUME })).toBeVisible();
    expect(pane("tab-a").queryByRole("button", { name: RESUME })).toBeNull();
    expect(pane("tab-b").queryByRole("button", { name: RESUME })).toBeNull();

    fireEvent.click(pane("tab-c").getByRole("button", { name: RESUME }));
    await waitFor(() => expect(live()).toEqual(["tab-b", "tab-c"]));
    expect(pane("tab-c").queryByRole("button", { name: RESUME })).toBeNull();
    expect(pane("tab-a").getByRole("button", { name: RESUME })).toBeVisible();
    const requested = bus.controls.flatMap((control) =>
      (control.replace ?? []).flatMap(({ topic, scope }) =>
        topic === "browser.frame" &&
        scope.kind === "project" &&
        scope.resource_id
          ? [scope.resource_id]
          : [],
      ),
    );
    expect([...new Set(requested)]).toEqual(tabIds);
  });
});
