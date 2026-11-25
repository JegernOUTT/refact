import { http, HttpResponse } from "msw";
import { act as testingAct } from "@testing-library/react";
import type { act as reactDomAct } from "react-dom/test-utils";
import { QueryStatus } from "@reduxjs/toolkit/query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  browserEventBus,
  browserFrame,
  browserResourceKey,
  browserStatusKey,
  mockFrameDecoder,
} from "../../__fixtures__/browserEventBus";
import { server } from "../../utils/mockServer";
import {
  createDefaultChatState,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "../../utils/test-utils";
import {
  browserApi,
  type ProjectBrowserInputHealth,
} from "../../services/refact/browser";
import { topicKeyId } from "../../services/refact/eventBus/protocol";
import { applyChatEvent } from "../Chat/Thread/actions";
import { useProjectBrowserAutoOpen } from "../Workspace/useProjectBrowserAutoOpen";
import {
  closeTab,
  openTab,
  selectBrowserViewOwners,
  showBrowserTabForChat,
} from "../Workspace/workspaceSlice";
import { framePosition } from "./projectBrowserFrame";
import { PaneSurfaceActivityProvider } from "../Workspace/PaneHeaderContext";
import { ProjectBrowserTabSurface } from "./ProjectBrowserTabSurface";
import {
  selectBrowserStatusProjection,
  selectBrowserTabAwaitingStatus,
  selectProjectBrowserStatus,
} from "./browserViews";
import { BrowserToggleButton } from "../../components/Buttons/BrowserToggleButton";

const act = testingAct as typeof reactDomAct;

const tab = (tabId: string, url: string, title: string) => ({
  tab_id: tabId,
  url,
  title,
  active: false,
  name: null,
  opened_by_chat: null,
  last_chat: null,
  last_used_ms: null,
});

const frame = {
  runtime_id: "runtime-a",
  tab_id: "tab-b",
  mime: "image/png",
  data: "iVBORw0KGgo=",
  width: 600,
  height: 300,
  viewport: { width: 1200, height: 600, device_scale_factor: 1 },
  url: "https://example.test/b",
  title: "Example B",
  spatial_input: true,
  spatial_revision: "1",
};

const liveStatus = {
  project_id: "test-project",
  running: true,
  connected: true,
  runtime_id: "runtime-a",
  active_tab: "tab-a",
  tabs: [
    tab("tab-a", "https://example.test/a", "Example A"),
    tab("tab-b", frame.url, frame.title),
  ],
};

const ackTimeout = { state: "stalled", reason: "ack_timeout" } as const;
const backlog = { state: "stalled", reason: "backlog" } as const;
const unavailable = {
  state: "unavailable",
  reason: "connection_lost",
} as const;
const inputHealth = (
  revision: number,
  state:
    | { state: "ready"; reason: null }
    | typeof ackTimeout
    | typeof backlog
    | typeof unavailable = {
    state: "ready",
    reason: null,
  },
  extra: Partial<
    Pick<ProjectBrowserInputHealth, "connection_epoch" | "last_error">
  > = {},
): ProjectBrowserInputHealth => ({
  ...state,
  pending_events: state.state === "stalled" ? 1 : 0,
  oldest_pending_ms: state.state === "stalled" ? 1000 : null,
  revision,
  connection_epoch: 1,
  last_error: null,
  ...extra,
});

const inputTarget = { runtime_id: frame.runtime_id, tab_id: frame.tab_id };
const spatialHint =
  "Browser geometry is not yet verified. Clicking and scrolling are unavailable for this frame.";
const inputReceipt = (health = inputHealth(1), target = inputTarget) =>
  HttpResponse.json(
    { ok: true, ...target, input_delivery: "sent", input: health },
    { status: 202 },
  );
const refusal = (health = inputHealth(2, ackTimeout), target = inputTarget) =>
  HttpResponse.json(
    {
      code: "page_not_responding",
      detail: "The page has not confirmed its earlier input",
      ...target,
      input: health,
    },
    { status: 409 },
  );

const originalVisibility = Object.getOwnPropertyDescriptor(
  document,
  "visibilityState",
);
let decoder: ReturnType<typeof mockFrameDecoder>;
let migrationRequests = 0;

beforeEach(() => {
  decoder = mockFrameDecoder();
  migrationRequests = 0;
  server.use(
    http.post("*/v1/browser/project/migration/*", () => {
      migrationRequests += 1;
      return HttpResponse.json({});
    }),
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
  if (originalVisibility)
    Object.defineProperty(document, "visibilityState", originalVisibility);
  else Reflect.deleteProperty(document, "visibilityState");
  vi.restoreAllMocks();
});

const frameKey = browserResourceKey("browser.frame", "tab-b");
let bus: ReturnType<typeof browserEventBus>;

function renderBrowser(...args: Parameters<typeof render>) {
  const view = render(...args);
  if (!args[1]?.store) bus.start(view.store);
  return view;
}

function configureBus(
  status: unknown = liveStatus,
  initialFrame?: ReturnType<typeof browserFrame>,
) {
  bus = browserEventBus(status);
  if (initialFrame) bus.frame(initialFrame);
}

const waitForFrameInterest = (expected = true) =>
  waitFor(() => expect(bus.has(frameKey)).toBe(expected));

describe("Project browser tab surface", () => {
  it("maps displayed screenshot pixels to CSS viewport coordinates and rejects letterboxing", () => {
    const bounds = { left: 10, top: 20, width: 300, height: 200 };
    expect(framePosition(frame, bounds, 160, 120)).toEqual({ x: 600, y: 300 });
    expect(framePosition(frame, bounds, 160, 25)).toBeNull();
  });

  it("requests frames and resizes for its own tab, not the tool's active tab", async () => {
    const resizes: unknown[] = [];
    configureBus(liveStatus, browserFrame());
    server.use(
      http.post("*/v1/browser/project/resize", async ({ request }) => {
        resizes.push(await request.json());
        return HttpResponse.json({ applied: true });
      }),
    );
    renderBrowser(<ProjectBrowserTabSurface tabId="tab-b" />);
    await screen.findByRole("img", { name: "Browser page" });
    expect(bus.has(frameKey)).toBe(true);
    expect(bus.has(browserResourceKey("browser.frame", "tab-a"))).toBe(false);
    expect(resizes[0]).toEqual({
      width: 800,
      height: 400,
      tab_id: "tab-b",
      runtime_id: "runtime-a",
      device_scale_factor: 1,
    });
    expect(screen.getByRole("textbox", { name: "Address" })).toHaveValue(
      frame.url,
    );
  });

  it("sends ordered key and paste input fenced on the runtime and tab", async () => {
    const inputs: unknown[] = [];
    configureBus(liveStatus, browserFrame());
    server.use(
      http.post("*/v1/browser/project/resize", () =>
        HttpResponse.json({ applied: true }),
      ),
      http.post("*/v1/browser/project/input", async ({ request }) => {
        inputs.push(await request.json());
        return HttpResponse.json({ ok: true });
      }),
    );
    renderBrowser(<ProjectBrowserTabSurface tabId="tab-b" />);
    const sink = await screen.findByRole("textbox", {
      name: "Browser page input",
    });
    fireEvent.keyDown(sink, { key: "Backspace" });
    fireEvent.keyDown(sink, { key: "x" });
    fireEvent.input(sink, { target: { value: "x" }, inputType: "insertText" });
    fireEvent.input(sink, {
      target: { value: "世界" },
      inputType: "insertText",
    });
    fireEvent.compositionStart(sink);
    fireEvent.input(sink, { target: { value: "か" }, isComposing: true });
    fireEvent.input(sink, { target: { value: "漢字" }, isComposing: true });
    fireEvent.compositionEnd(sink, { data: "漢字" });
    fireEvent.input(sink, {
      target: { value: "漢字" },
      inputType: "insertFromComposition",
    });
    fireEvent.paste(sink, { clipboardData: { getData: () => "hello" } });
    expect(fireEvent.keyDown(sink, { key: "k", ctrlKey: true })).toBe(true);
    expect(fireEvent.keyDown(sink, { key: "Tab" })).toBe(true);
    fireEvent.keyDown(sink, { key: "Escape" });
    await waitFor(() =>
      expect(inputs).toEqual([
        {
          runtime_id: "runtime-a",
          tab_id: "tab-b",
          kind: "key",
          key: "Backspace",
          modifiers: [],
        },
        ...["x", "世界", "漢字"].map((text) => ({
          runtime_id: "runtime-a",
          tab_id: "tab-b",
          kind: "text",
          text,
        })),
        {
          runtime_id: "runtime-a",
          tab_id: "tab-b",
          kind: "text",
          text: "hello",
        },
      ]),
    );
  });

  it("preserves an address draft after validation or navigation fails", async () => {
    controlledFrames();
    const urls: string[] = [];
    server.use(
      http.post("*/v1/browser/project/navigate", async ({ request }) => {
        urls.push(((await request.json()) as { url: string }).url);
        return HttpResponse.json(
          { detail: "Cannot resolve this host" },
          { status: 422 },
        );
      }),
    );
    renderBrowser(<ProjectBrowserTabSurface tabId="tab-b" />);
    const address = await screen.findByRole("textbox", { name: "Address" });
    const go = screen.getByRole("button", { name: "Go" });
    fireEvent.change(address, { target: { value: "//bad.test" } });
    fireEvent.click(go);
    expect(await screen.findByRole("alert")).toHaveTextContent(/address/i);
    expect(address).toHaveValue("//bad.test");
    expect(urls).toEqual([]);
    fireEvent.change(address, { target: { value: "unknown.test/path" } });
    fireEvent.click(go);
    await screen.findByText("Cannot resolve this host");
    expect(urls).toEqual(["https://unknown.test/path"]);
    expect(address).toHaveValue("unknown.test/path");
  });

  it("navigates its own tab", async () => {
    const navigations: unknown[] = [];
    configureBus(liveStatus, browserFrame());
    server.use(
      http.post("*/v1/browser/project/resize", () =>
        HttpResponse.json({ applied: true }),
      ),
      http.post("*/v1/browser/project/navigate", async ({ request }) => {
        navigations.push(await request.json());
        return HttpResponse.json(liveStatus);
      }),
    );
    renderBrowser(<ProjectBrowserTabSurface tabId="tab-b" />);
    const reload = await screen.findByRole("button", { name: "Reload" });
    await waitFor(() => expect(reload).toBeEnabled());
    fireEvent.click(reload);
    await waitFor(() =>
      expect(navigations).toEqual([{ op: "reload", tab_id: "tab-b" }]),
    );
  });

  it("shows a closed state when the Chromium tab is gone, without any migration UI", async () => {
    configureBus({ ...liveStatus, tabs: [liveStatus.tabs[0]] });
    renderBrowser(<ProjectBrowserTabSurface tabId="tab-b" />);
    expect(
      await screen.findByRole("heading", {
        name: "This browser tab is closed",
      }),
    ).toBeInTheDocument();
    expect(screen.getByText(/Browser rail/)).toBeInTheDocument();
    expect(screen.queryByText(/profile/i)).not.toBeInTheDocument();
    expect(screen.queryByRole("combobox")).not.toBeInTheDocument();
    expect(migrationRequests).toBe(0);
  });

  it("shows a closed state when the engine reports the tab as gone", async () => {
    controlledFrames();
    bus.topicError(frameKey, "not_found");
    renderBrowser(<ProjectBrowserTabSurface tabId="tab-b" />);
    expect(
      await screen.findByRole("heading", {
        name: "This browser tab is closed",
      }),
    ).toBeInTheDocument();
  });

  it("shows a closed tab and never starts the browser when it is not running", async () => {
    let starts = 0;
    configureBus(stopped);
    server.use(
      http.post("*/v1/browser/project/start", () => {
        starts += 1;
        return HttpResponse.json({ ...liveStatus, launched: true });
      }),
    );
    renderBrowser(<ProjectBrowserTabSurface tabId="tab-b" />);
    expect(
      await screen.findByRole("heading", {
        name: "This browser tab is closed",
      }),
    ).toBeInTheDocument();
    expect(screen.getByText(/Browser rail/)).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Start browser" }),
    ).not.toBeInTheDocument();
    expect(starts).toBe(0);
    expect(migrationRequests).toBe(0);
  });

  it("keeps the last frame while unavailable and resumes on the same topic", async () => {
    controlledFrames();
    renderBrowser(<ProjectBrowserTabSurface tabId="tab-b" />);
    await waitForFrameInterest();
    bus.frame(browserFrame());
    const image = await screen.findByRole("img", { name: "Browser page" });
    const controls = bus.controls.length;
    bus.unavailable(frameKey);
    await screen.findByText("Reconnecting to browser…");
    expect(image).toBeVisible();
    expect(sinkByName()).toBeDisabled();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    bus.frame(browserFrame({ url: "https://example.test/resumed" }));
    await waitFor(() => expect(sinkByName()).toBeEnabled());
    expect(screen.getByRole("textbox", { name: "Address" })).toHaveValue(
      "https://example.test/resumed",
    );
    expect(bus.controls).toHaveLength(controls);
    expect(bus.opens).toHaveLength(1);
  });

  it("does not treat a busy status without tabs as a closed tab", async () => {
    configureBus({ ...liveStatus, busy: true, tabs: [] });
    const { store } = renderBrowser(<ProjectBrowserTabSurface tabId="tab-b" />);
    await waitFor(() =>
      expect(selectProjectBrowserStatus(store.getState())?.busy).toBe(true),
    );
    expect(
      screen.getByText("Waiting for a browser frame…"),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("heading", { name: "This browser tab is closed" }),
    ).not.toBeInTheDocument();
  });

  it("only subscribes for active panes and isolates simultaneous frame keys", async () => {
    controlledFrames();
    const aKey = browserResourceKey("browser.frame", "tab-a");
    const surfaces = (active: boolean) => (
      <>
        <PaneSurfaceActivityProvider active>
          <ProjectBrowserTabSurface tabId="tab-a" />
        </PaneSurfaceActivityProvider>
        {paneView(active)}
      </>
    );
    const { rerender } = renderBrowser(surfaces(false));
    await waitFor(() => expect(bus.has(aKey)).toBe(true));
    expect(bus.has(frameKey)).toBe(false);
    bus.frame(
      browserFrame({ tab_id: "tab-a", url: "https://example.test/frame-a" }),
    );
    await screen.findByRole("img", { name: "Browser page" });
    rerender(surfaces(true));
    await waitForFrameInterest();
    bus.frame(browserFrame({ url: "https://example.test/frame-b" }));
    await waitFor(() =>
      expect(screen.getAllByRole("img", { name: "Browser page" })).toHaveLength(
        2,
      ),
    );
    expect(
      screen
        .getAllByRole("textbox", { name: "Address" })
        .map((input) => (input as HTMLInputElement).value),
    ).toEqual(["https://example.test/frame-a", "https://example.test/frame-b"]);
    expect(bus.opens).toHaveLength(1);
  });
});

function controlledFrames(status: unknown = liveStatus) {
  configureBus(status);
  const resizes: unknown[] = [];
  server.use(
    http.post("*/v1/browser/project/resize", async ({ request }) => {
      resizes.push(await request.json());
      return HttpResponse.json({ applied: true });
    }),
  );
  return { resizes };
}

const paneView = (active: boolean) => (
  <PaneSurfaceActivityProvider active={active}>
    <ProjectBrowserTabSurface tabId="tab-b" />
  </PaneSurfaceActivityProvider>
);

function inputGate(
  response = (count: number) => inputReceipt(inputHealth(count)),
) {
  const requests: {
    text?: string;
    x?: number;
    y?: number;
    spatial_revision?: string;
  }[] = [];
  let release: () => void = () => {
    throw new Error("no pending input");
  };
  const gate = new Promise<void>((resolve) => {
    release = resolve;
  });
  server.use(
    http.post("*/v1/browser/project/input", async ({ request }) => {
      requests.push((await request.json()) as (typeof requests)[number]);
      await gate;
      return response(requests.length);
    }),
  );
  return { requests, release };
}

const sinkByName = () =>
  screen.getByRole("textbox", { name: "Browser page input" });
const sendText = (text: string) =>
  fireEvent.input(sinkByName(), {
    target: { value: text },
    inputType: "insertText",
  });
const clickInFrame = () => {
  const image = screen.getByRole("img", { name: "Browser page" });
  const bounds = vi
    .spyOn(image, "getBoundingClientRect")
    .mockReturnValue(new DOMRect(0, 0, 800, 400));
  fireEvent.click(image, { clientX: 400, clientY: 200 });
  return bounds;
};

function inputStatus(
  own?: ProjectBrowserInputHealth,
  other?: ProjectBrowserInputHealth,
) {
  return {
    ...liveStatus,
    tabs: [
      { ...liveStatus.tabs[0], input: other },
      { ...liveStatus.tabs[1], input: own },
    ],
  };
}

async function openInputSurface(
  own?: ProjectBrowserInputHealth,
  other?: ProjectBrowserInputHealth,
) {
  const { resizes } = controlledFrames(inputStatus(own, other));
  const surface = renderBrowser(paneView(true));
  await waitForFrameInterest();
  bus.frame(browserFrame());
  const image = await screen.findByRole("img", { name: "Browser page" });
  return {
    ...surface,
    resizes,
    image,
    initialControls: bus.controls.length,
    publishHealth: async (
      own?: ProjectBrowserInputHealth,
      other?: ProjectBrowserInputHealth,
    ) => {
      const state = () => surface.store.getState();
      const before = selectBrowserStatusProjection(state())?.frame;
      bus.status(inputStatus(own, other));
      await waitFor(() =>
        expect(selectBrowserStatusProjection(state())?.frame).not.toBe(before),
      );
    },
  };
}

describe("Project browser input health", () => {
  it("keeps the frame stream on a refusal, drops unsent input, and recovers only from newer same-tab ready health", async () => {
    const gate = inputGate((count) =>
      count === 1 ? refusal() : inputReceipt(inputHealth(4)),
    );
    const { image, publishHealth, resizes, initialControls } =
      await openInputSurface(inputHealth(1), inputHealth(10, backlog));
    const sink = sinkByName();
    expect(sink).not.toHaveAttribute("readonly");
    act(() => sink.focus());
    sendText("refused");
    sendText("queued and discarded");
    await waitFor(() =>
      expect(gate.requests).toMatchObject([{ text: "refused" }]),
    );
    gate.release();
    await screen.findByText("Page not responding to input");
    const region = document.getElementById(
      sink.getAttribute("aria-describedby") ?? "",
    );
    expect(region).toHaveAttribute("role", "status");
    expect(region).toHaveAttribute("aria-live", "polite");
    expect(region).toHaveTextContent(
      "New input is paused. Earlier input may still take effect.",
    );
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(sink).toHaveFocus();
    expect(sink).toHaveAttribute("readonly");
    expect(sink).toHaveAttribute("aria-disabled", "true");
    expect(screen.getByRole("button", { name: "Reload" })).toBeEnabled();
    expect(resizes).toHaveLength(1);
    expect(image).toBeInTheDocument();

    sendText("blocked");
    fireEvent.keyDown(sink, { key: "Enter" });
    fireEvent.paste(sink, {
      clipboardData: { getData: () => "blocked paste" },
    });
    fireEvent.compositionStart(sink);
    fireEvent.compositionEnd(sink, { data: "blocked composition" });
    clickInFrame();
    fireEvent.wheel(image, { clientX: 400, clientY: 200, deltaY: 100 });

    await publishHealth(inputHealth(2), inputHealth(11));
    expect(sink).toHaveAttribute("readonly");
    await publishHealth(inputHealth(99, undefined, { connection_epoch: 0 }));
    expect(sink).toHaveAttribute("readonly");
    await publishHealth({ ...inputHealth(99), pending_events: -1 });
    expect(sink).toHaveAttribute("readonly");
    await publishHealth(undefined, inputHealth(12));
    expect(sink).toHaveAttribute("readonly");
    expect(gate.requests).toHaveLength(1);

    bus.frame(browserFrame({ url: "https://example.test/during-stall" }));
    await waitFor(() =>
      expect(screen.getByRole("textbox", { name: "Address" })).toHaveValue(
        "https://example.test/during-stall",
      ),
    );
    await publishHealth(inputHealth(3));
    expect(sink).not.toHaveAttribute("readonly");
    expect(sink).toHaveFocus();
    expect(region).toHaveTextContent("Page input resumed.");
    expect(
      screen.queryByText("Page not responding to input"),
    ).not.toBeInTheDocument();
    await publishHealth(inputHealth(2, ackTimeout), inputHealth(13, backlog));
    expect(sink).not.toHaveAttribute("readonly");
    sendText("new gesture");
    await waitFor(() =>
      expect(gate.requests).toMatchObject([
        { text: "refused" },
        { text: "new gesture" },
      ]),
    );
    expect(bus.opens).toHaveLength(1);
    expect(bus.controls).toHaveLength(initialControls);
  });

  it("preserves receipt health across a same-store remount until a newer bus snapshot", async () => {
    const gate = inputGate(() => refusal());
    const { store, unmount, publishHealth } = await openInputSurface(
      inputHealth(1),
    );
    sendText("refused");
    await waitFor(() => expect(gate.requests).toHaveLength(1));
    gate.release();
    await screen.findByText("Page not responding to input");
    unmount();
    await waitForFrameInterest(false);
    renderBrowser(paneView(true), { store });
    await waitForFrameInterest();
    bus.frame(browserFrame());
    await screen.findByRole("img", { name: "Browser page" });
    expect(sinkByName()).toHaveAttribute("readonly");
    sendText("still blocked");
    await publishHealth(inputHealth(3));
    expect(sinkByName()).not.toHaveAttribute("readonly");
    expect(gate.requests).toHaveLength(1);
    expect(bus.opens).toHaveLength(1);
  });

  it("receives a quiet page's stall and recovery solely from status on the shared bus", async () => {
    const gate = inputGate(() => inputReceipt(inputHealth(2)));
    const { initialControls, publishHealth } = await openInputSurface(
      inputHealth(1),
    );
    sendText("sent without waiting for Chrome ACK");
    await waitFor(() => expect(gate.requests).toHaveLength(1));
    gate.release();
    await publishHealth(inputHealth(3, ackTimeout));
    expect(sinkByName()).toHaveAttribute("readonly");
    await publishHealth(inputHealth(4));
    expect(screen.getByText("Page input resumed.")).toBeInTheDocument();
    expect(sinkByName()).not.toHaveAttribute("readonly");
    expect(gate.requests).toHaveLength(1);
    expect(decoder.decode).toHaveBeenCalledTimes(1);
    expect(bus.opens).toHaveLength(1);
    expect(bus.controls).toHaveLength(initialControls);
  });

  it("latches the stall reason and does not reannounce recovery on pane reactivation", async () => {
    const { publishHealth, rerender } = await openInputSurface(inputHealth(1));
    await publishHealth(inputHealth(2, backlog));
    const stall = screen.getByText("Waiting for the page to catch up");
    const region = stall.closest('[role="status"]');
    if (!region) throw new Error("Expected an input status region");
    const onStatusChange = vi.fn<() => void>();
    const observer = new MutationObserver(() => onStatusChange());
    observer.observe(region, {
      childList: true,
      subtree: true,
      characterData: true,
    });
    try {
      await publishHealth(inputHealth(3, ackTimeout));
      expect(screen.getByText("Waiting for the page to catch up")).toBe(stall);
      expect(onStatusChange).not.toHaveBeenCalled();
    } finally {
      observer.disconnect();
    }
    await publishHealth(inputHealth(4));
    expect(region).toHaveTextContent("Page input resumed.");
    rerender(paneView(false));
    rerender(paneView(true));
    expect(region).not.toHaveTextContent("Page input resumed.");
  });

  it("pauses on a 202 receipt with backlog and announces the unconfirmed warning once", async () => {
    const last_error = {
      code: "input_unconfirmed",
      detail: "Earlier input could not be confirmed",
    } as const;
    const gate = inputGate(() =>
      inputReceipt(inputHealth(1, backlog, { last_error })),
    );
    const { publishHealth, rerender } = await openInputSurface();
    sendText("written to Chrome");
    sendText("queued but not written");
    await waitFor(() => expect(gate.requests).toHaveLength(1));
    gate.release();
    await screen.findByText("Waiting for the page to catch up");
    const warning = screen.getByText(last_error.detail);
    const warningRegion = warning.closest('[role="status"]');
    expect(warningRegion).toHaveAttribute("aria-live", "polite");
    const onWarningChange = vi.fn<() => void>();
    const observer = new MutationObserver(() => onWarningChange());
    if (!(warningRegion instanceof HTMLElement))
      throw new Error("Expected a warning region");
    observer.observe(warningRegion, {
      childList: true,
      subtree: true,
      characterData: true,
    });
    try {
      await publishHealth({
        ...inputHealth(2, backlog, { last_error }),
        pending_events: 3,
      });
      expect(screen.getAllByText(last_error.detail)).toHaveLength(1);
      expect(screen.getByText(last_error.detail)).toBe(warning);
      expect(onWarningChange).not.toHaveBeenCalled();

      await publishHealth(inputHealth(3, undefined, { last_error }));
      expect(sinkByName()).not.toHaveAttribute("readonly");
      expect(within(warningRegion).getByText(last_error.detail)).toBe(warning);
      expect(onWarningChange).not.toHaveBeenCalled();
    } finally {
      observer.disconnect();
    }
    rerender(paneView(false));
    await waitForFrameInterest(false);
    rerender(paneView(true));
    expect(screen.getByText(last_error.detail)).toBeVisible();
    expect(warningRegion).not.toHaveTextContent(last_error.detail);
    await waitForFrameInterest();
    bus.frame(browserFrame());
    await waitFor(() => expect(sinkByName()).not.toBeDisabled());
    await publishHealth(inputHealth(4));
    expect(sinkByName()).not.toHaveAttribute("readonly");
    expect(screen.queryByText(last_error.detail)).not.toBeInTheDocument();
    await publishHealth(inputHealth(5, undefined, { last_error }));
    const beforeEpoch = within(warningRegion).getByText(last_error.detail);
    await publishHealth(
      inputHealth(0, undefined, { connection_epoch: 2, last_error }),
    );
    const afterEpoch = within(warningRegion).getByText(last_error.detail);
    expect(afterEpoch).not.toBe(beforeEpoch);

    const changedError = {
      ...last_error,
      detail: "Later input was not confirmed",
    };
    await publishHealth(
      inputHealth(1, undefined, {
        connection_epoch: 2,
        last_error: changedError,
      }),
    );
    expect(within(warningRegion).getByText(changedError.detail)).not.toBe(
      afterEpoch,
    );
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(gate.requests).toMatchObject([{ text: "written to Chrome" }]);
    expect(bus.opens).toHaveLength(1);
  });

  it.each([
    ["an older ready receipt", () => inputReceipt(inputHealth(2))],
    ["a legacy 200 receipt", () => HttpResponse.json({ ok: true })],
  ] as const)("does not clear a newer stall on %s", async (_label, reply) => {
    const gate = inputGate(reply);
    const { publishHealth, initialControls } = await openInputSurface(
      inputHealth(1),
    );
    sendText("in flight");
    sendText("discarded");
    await waitFor(() => expect(gate.requests).toHaveLength(1));
    await publishHealth(inputHealth(3, ackTimeout));
    gate.release();
    await screen.findByText("Page not responding to input");
    await publishHealth(undefined);
    sendText("still blocked");
    expect(sinkByName()).toHaveAttribute("readonly");
    expect(gate.requests).toHaveLength(1);
    expect(bus.controls).toHaveLength(initialControls);
  });

  it("drops only gestures queued before the recovery when a stalled response arrives late", async () => {
    const gate = inputGate((count) =>
      count === 1 ? refusal() : inputReceipt(inputHealth(5)),
    );
    const { publishHealth, initialControls } = await openInputSurface(
      inputHealth(1),
    );
    sendText("refused");
    sendText("must not send");
    await waitFor(() => expect(gate.requests).toHaveLength(1));
    await publishHealth(inputHealth(3));
    sendText("new input");
    expect(gate.requests).toMatchObject([{ text: "refused" }]);
    gate.release();
    await waitFor(() =>
      expect(gate.requests).toMatchObject([
        { text: "refused" },
        { text: "new input" },
      ]),
    );
    expect(sinkByName()).not.toHaveAttribute("readonly");
    expect(bus.controls).toHaveLength(initialControls);
  });

  it("requires both a newer connection epoch and fresh pixels after unavailable input", async () => {
    const gate = inputGate(() => inputReceipt(inputHealth(2, unavailable)));
    const { publishHealth, initialControls } = await openInputSurface(
      inputHealth(1),
    );
    sendText("connection lost");
    sendText("unsent");
    await waitFor(() => expect(gate.requests).toHaveLength(1));
    gate.release();
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Browser input connection was lost",
    );
    await publishHealth(inputHealth(0, undefined, { connection_epoch: 2 }));
    expect(sinkByName()).toBeDisabled();
    bus.frame(browserFrame());
    await waitFor(() => expect(sinkByName()).toBeEnabled());
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(gate.requests).toHaveLength(1);
    expect(bus.controls).toHaveLength(initialControls);
  });

  it("keeps the serial queue flowing on legacy 200 receipts and status without health", async () => {
    const gate = inputGate(() => HttpResponse.json({ ok: true }));
    const { initialControls } = await openInputSurface();
    sendText("first");
    sendText("second");
    await waitFor(() =>
      expect(gate.requests).toMatchObject([{ text: "first" }]),
    );
    gate.release();
    await waitFor(() =>
      expect(gate.requests).toMatchObject([
        { text: "first" },
        { text: "second" },
      ]),
    );
    expect(sinkByName()).not.toHaveAttribute("readonly");
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(bus.controls).toHaveLength(initialControls);
  });

  it.each([
    [
      "a receipt for another tab",
      () =>
        inputReceipt(inputHealth(2, backlog), {
          ...inputTarget,
          tab_id: "tab-a",
        }),
    ],
    [
      "a refusal for another runtime",
      () =>
        refusal(inputHealth(2, backlog), {
          ...inputTarget,
          runtime_id: "wrong-runtime",
        }),
    ],
    ["an invalid 202 receipt", () => inputReceipt(inputHealth(-1, backlog))],
  ] as const)("does not trust %s", async (_label, reply) => {
    const gate = inputGate(reply);
    const { initialControls } = await openInputSurface(inputHealth(1));
    sendText("uncertain");
    sendText("dropped");
    await waitFor(() => expect(gate.requests).toHaveLength(1));
    gate.release();
    await screen.findByRole("alert");
    expect(bus.controls).toHaveLength(initialControls);
    expect(sinkByName()).toBeDisabled();
    expect(
      screen.queryByText("Waiting for the page to catch up"),
    ).not.toBeInTheDocument();
    expect(gate.requests).toHaveLength(1);
  });

  it("shows the shutdown detail without sending more queued input", async () => {
    const detail = "Input was not sent because the engine is stopping";
    const gate = inputGate(() =>
      HttpResponse.json(
        { code: "engine_shutting_down", detail },
        { status: 503 },
      ),
    );
    const { initialControls } = await openInputSurface();
    sendText("not sent");
    sendText("dropped");
    await waitFor(() => expect(gate.requests).toHaveLength(1));
    gate.release();
    expect(await screen.findByRole("alert")).toHaveTextContent(detail);
    expect(gate.requests).toHaveLength(1);
    expect(bus.opens).toHaveLength(1);
    expect(bus.controls).toHaveLength(initialControls);
  });

  it("fences pixels for an unrelated 503 without retrying or opening a feed", async () => {
    const detail = "the engine is shutting down; the input was not sent";
    const gate = inputGate(() =>
      HttpResponse.json({ detail, code: "unavailable" }, { status: 503 }),
    );
    const { initialControls } = await openInputSurface(inputHealth(1));
    sendText("uncertain");
    sendText("dropped");
    await waitFor(() => expect(gate.requests).toHaveLength(1));
    gate.release();
    expect(await screen.findByRole("alert")).toHaveTextContent(detail);
    expect(bus.controls).toHaveLength(initialControls);
    expect(sinkByName()).toBeDisabled();
    expect(gate.requests).toHaveLength(1);
  });
});

describe("Project browser live frame lifetime", () => {
  it("invalidates a held press and queued click when the workspace owner changes", async () => {
    controlledFrames();
    const gate = inputGate();
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const { store } = renderBrowser(paneView(true), {
      preloadedState: { chat },
    });
    act(() => {
      store.dispatch(openTab(`chat:${chatId}`));
      store.dispatch(showBrowserTabForChat({ chatId, tabId: "tab-b" }));
    });
    await waitForFrameInterest();
    expect(selectBrowserViewOwners(store.getState())["tab-b"]).toBe(chatId);
    bus.frame(browserFrame());
    const first = await screen.findByRole("img", { name: "Browser page" });
    sendText("already dispatched");
    await waitFor(() => expect(gate.requests).toHaveLength(1));
    clickInFrame();
    fireEvent.pointerDown(first, { clientX: 400, clientY: 200 });
    act(() => {
      store.dispatch(closeTab("browser:tab-b"));
      gate.release();
    });
    expect(selectBrowserViewOwners(store.getState())["tab-b"]).toBeUndefined();
    await waitFor(() => expect(first).not.toBeInTheDocument());
    bus.frame(browserFrame());
    const current = await screen.findByRole("img", { name: "Browser page" });
    fireEvent.pointerUp(current, { clientX: 400, clientY: 200 });
    const bounds = vi
      .spyOn(current, "getBoundingClientRect")
      .mockReturnValue(new DOMRect(0, 0, 800, 400));
    fireEvent.click(current, { detail: 1, clientX: 400, clientY: 200 });
    expect(bounds).not.toHaveBeenCalled();
    fireEvent.pointerDown(current, { clientX: 400, clientY: 200 });
    fireEvent.click(current, { detail: 1, clientX: 400, clientY: 200 });
    await waitFor(() =>
      expect(gate.requests).toMatchObject([
        { kind: "text", text: "already dispatched" },
        { kind: "click", spatial_revision: "1" },
      ]),
    );
  });

  it.each([
    { spatial_input: undefined },
    { spatial_revision: undefined },
    { spatial_input: "true" },
    { spatial_revision: 1 },
    { spatial_input: true, spatial_revision: "" },
    { spatial_input: false, spatial_revision: "1" },
  ])("rejects a malformed spatial proof pair: %j", async (pair) => {
    controlledFrames();
    renderBrowser(paneView(true));
    await waitForFrameInterest();
    bus.frame(browserFrame());
    const image = await screen.findByRole("img", { name: "Browser page" });
    bus.snapshot(frameKey, { ...browserFrame(), ...pair });
    await screen.findByText("Could not decode browser frame");
    expect(image).toBeInTheDocument();
    expect(sinkByName()).toBeDisabled();
    expect(decoder.decode).toHaveBeenCalledTimes(1);
  });

  it("paints a display-only viewport, keeps focused keyboard input, and coalesces explicit recovery", async () => {
    const { resizes } = controlledFrames();
    const gate = inputGate();
    gate.release();
    renderBrowser(paneView(true));
    await waitForFrameInterest();
    const viewport = { width: 1280, height: 720, device_scale_factor: 2 };
    bus.frame(
      browserFrame({ spatial_input: false, spatial_revision: "", viewport }),
    );
    const image = await screen.findByRole("img", { name: "Browser page" });
    const sink = sinkByName();
    expect(sink).toHaveAccessibleDescription(spatialHint);
    expect(sink).toBeEnabled();
    expect(resizes).toHaveLength(1);
    const bounds = clickInFrame();
    fireEvent.wheel(image, { clientX: 400, clientY: 200, deltaY: 100 });
    expect(bounds).not.toHaveBeenCalled();
    fireEvent.pointerOver(image);
    fireEvent.focus(sink);
    await waitFor(() => expect(resizes).toEqual([resizes[0], resizes[0]]));
    fireEvent.focus(sink);
    fireEvent.keyDown(sink, { key: "Enter" });
    sendText("still available");
    await waitFor(() =>
      expect(gate.requests).toEqual([
        { ...inputTarget, kind: "key", key: "Enter", modifiers: [] },
        { ...inputTarget, kind: "text", text: "still available" },
      ]),
    );
    expect(resizes).toHaveLength(2);

    bus.frame(browserFrame({ viewport }));
    expect(await screen.findByText(spatialHint)).toBeVisible();
    expect(image).toBeInTheDocument();
    expect(decoder.decode).toHaveBeenCalledTimes(1);
    bus.frame(browserFrame({ spatial_revision: "trusted" }));
    await waitFor(() =>
      expect(screen.queryByText(spatialHint)).not.toBeInTheDocument(),
    );
    expect(gate.requests).toHaveLength(2);
    clickInFrame();
    await waitFor(() =>
      expect(gate.requests[2]).toMatchObject({
        ...inputTarget,
        kind: "click",
        spatial_revision: "trusted",
        x: 400,
        y: 200,
      }),
    );
  });

  it.each(["press", "wheel"] as const)(
    "uses a fresh %s to wake proof after it expires beneath an already-present pointer",
    async (gesture) => {
      const { resizes } = controlledFrames();
      const gate = inputGate();
      gate.release();
      renderBrowser(paneView(true));
      await waitForFrameInterest();
      bus.frame(browserFrame({ spatial_revision: "before-expiry" }));
      const first = await screen.findByRole("img", { name: "Browser page" });
      fireEvent.pointerOver(first);
      bus.frame(browserFrame({ spatial_input: false, spatial_revision: "" }));
      await waitFor(() => expect(first).not.toBeInTheDocument());
      const expired = screen.getByRole("img", { name: "Browser page" });
      expect(resizes).toHaveLength(1);
      if (gesture === "press")
        fireEvent.pointerDown(expired, { clientX: 400, clientY: 200 });
      else
        fireEvent.wheel(expired, { clientX: 400, clientY: 200, deltaY: 100 });
      await waitFor(() => expect(resizes).toEqual([resizes[0], resizes[0]]));
      expect(gate.requests).toEqual([]);
      bus.frame(browserFrame({ spatial_revision: "after-expiry" }));
      await waitFor(() => expect(expired).not.toBeInTheDocument());
      const current = screen.getByRole("img", { name: "Browser page" });
      if (gesture === "press") {
        fireEvent.pointerUp(current, { clientX: 400, clientY: 200 });
        expect(clickInFrame()).not.toHaveBeenCalled();
        fireEvent.pointerDown(current, { clientX: 400, clientY: 200 });
        clickInFrame();
      } else {
        vi.spyOn(current, "getBoundingClientRect").mockReturnValue(
          new DOMRect(0, 0, 800, 400),
        );
        fireEvent.wheel(current, { clientX: 400, clientY: 200, deltaY: 200 });
      }
      await waitFor(() =>
        expect(gate.requests).toMatchObject([
          gesture === "press"
            ? { kind: "click", spatial_revision: "after-expiry" }
            : { kind: "wheel", spatial_revision: "after-expiry", dy: 200 },
        ]),
      );
      expect(resizes).toHaveLength(2);
    },
  );

  it("does not let a delayed definite refusal invalidate newer display-only pixels or queued keyboard input", async () => {
    const { resizes } = controlledFrames();
    let release: () => void = () => undefined;
    const held = new Promise<void>((resolve) => {
      release = resolve;
    });
    const requests: unknown[] = [];
    server.use(
      http.post("*/v1/browser/project/input", async ({ request }) => {
        requests.push(await request.json());
        if (requests.length === 1) {
          await held;
          return HttpResponse.json(
            { detail: "stale browser frame; the input was not sent" },
            { status: 409 },
          );
        }
        return inputReceipt();
      }),
    );
    renderBrowser(paneView(true));
    await waitForFrameInterest();
    bus.frame(browserFrame({ spatial_revision: "refused" }));
    const first = await screen.findByRole("img", { name: "Browser page" });
    clickInFrame();
    await waitFor(() =>
      expect(requests).toMatchObject([
        { kind: "click", spatial_revision: "refused" },
      ]),
    );
    bus.frame(browserFrame({ spatial_input: false, spatial_revision: "" }));
    await waitFor(() => expect(first).not.toBeInTheDocument());
    const current = screen.getByRole("img", { name: "Browser page" });
    sendText("after the new paint");
    release();
    await waitFor(() =>
      expect(requests).toMatchObject([
        { kind: "click", spatial_revision: "refused" },
        { kind: "text", text: "after the new paint" },
      ]),
    );
    expect(current).toBeInTheDocument();
    expect(sinkByName()).toBeEnabled();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    fireEvent.wheel(current, { clientX: 400, clientY: 200, deltaY: 100 });
    await waitFor(() => expect(resizes).toEqual([resizes[0], resizes[0]]));
    expect(requests).toHaveLength(2);
  });

  it("fences coalesced display-only receipts before decoding, preserving queued text and dropping gestures", async () => {
    controlledFrames();
    const gate = inputGate();
    renderBrowser(paneView(true));
    await waitForFrameInterest();
    const trusted = browserFrame({ spatial_revision: "trusted" });
    bus.frame(trusted);
    const first = await screen.findByRole("img", { name: "Browser page" });
    let releaseDecode: () => void = () => {
      throw new Error("decoder not held");
    };
    decoder.decode.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          releaseDecode = resolve;
        }),
    );
    bus.frame(trusted);
    await waitFor(() => expect(decoder.decode).toHaveBeenCalledTimes(2));
    sendText("in flight");
    await waitFor(() => expect(gate.requests).toHaveLength(1));
    expect(clickInFrame()).toHaveBeenCalled();
    fireEvent.wheel(first, { clientX: 400, clientY: 200, deltaY: 100 });
    sendText("queued text");
    fireEvent.pointerDown(first, { clientX: 400, clientY: 200 });
    bus.frame({ ...trusted, spatial_input: false, spatial_revision: "" });
    bus.frame(trusted);
    await screen.findByText(spatialHint);
    expect(first).toBeInTheDocument();
    expect(decoder.decode).toHaveBeenCalledTimes(2);
    gate.release();
    await waitFor(() =>
      expect(gate.requests).toEqual([
        { ...inputTarget, kind: "text", text: "in flight" },
        { ...inputTarget, kind: "text", text: "queued text" },
      ]),
    );
    let releaseRecovery: () => void = () => {
      throw new Error("recovery not held");
    };
    decoder.decode.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          releaseRecovery = resolve;
        }),
    );
    releaseDecode();
    await waitFor(() => expect(decoder.decode).toHaveBeenCalledTimes(3));
    expect(first).toBeInTheDocument();
    expect(screen.getByText(spatialHint)).toBeVisible();
    releaseRecovery();
    await waitFor(() => expect(first).not.toBeInTheDocument());
    expect(decoder.decode).toHaveBeenCalledTimes(3);
    const current = screen.getByRole("img", { name: "Browser page" });
    fireEvent.pointerUp(current, { clientX: 400, clientY: 200 });
    expect(clickInFrame()).not.toHaveBeenCalled();
    fireEvent.pointerDown(current, { clientX: 400, clientY: 200 });
    clickInFrame();
    await waitFor(() =>
      expect(gate.requests[2]).toMatchObject({
        kind: "click",
        spatial_revision: "trusted",
      }),
    );
  });

  it.each(["gap", "disconnect"] as const)(
    "keeps old pixels read-only through a frame %s until a fresh decode",
    async (loss) => {
      controlledFrames();
      const gate = inputGate();
      gate.release();
      renderBrowser(paneView(true));
      await waitForFrameInterest();
      bus.frame(browserFrame({ spatial_revision: "old" }));
      const image = await screen.findByRole("img", { name: "Browser page" });
      const controls = bus.controls.length;
      if (loss === "gap") bus.gap(frameKey);
      else bus.disconnect();
      await screen.findByText("Reconnecting to browser…");
      expect(image).toBeVisible();
      expect(
        screen.queryByText("This browser tab is closed"),
      ).not.toBeInTheDocument();
      expect(sinkByName()).toBeDisabled();
      clickInFrame();
      if (loss === "gap") {
        await waitFor(() => expect(bus.controls).toHaveLength(controls + 1));
        expect(bus.controls[controls]?.reset).toContainEqual(frameKey);
        expect(bus.opens).toHaveLength(1);
      } else {
        await waitFor(() => expect(bus.opens).toHaveLength(2));
      }
      await waitForFrameInterest();
      let decode: () => void = () => undefined;
      decoder.decode.mockImplementationOnce(
        () =>
          new Promise<void>((resolve) => {
            decode = resolve;
          }),
      );
      bus.frame(browserFrame({ spatial_revision: "fresh" }));
      await waitFor(() => expect(decoder.decode).toHaveBeenCalledTimes(2));
      expect(sinkByName()).toBeDisabled();
      clickInFrame();
      decode();
      await waitFor(() => expect(sinkByName()).toBeEnabled());
      clickInFrame();
      await waitFor(() => expect(gate.requests).toHaveLength(1));
      expect(gate.requests[0]).toMatchObject({ spatial_revision: "fresh" });
    },
  );
  it.each(["deactivate", "hide"])(
    "drops unsent input on %s and fences same-size resume until decode",
    async (action) => {
      controlledFrames();
      const gate = inputGate();
      const { rerender } = renderBrowser(paneView(true));
      await waitForFrameInterest();
      bus.frame(browserFrame({ spatial_revision: "first" }));
      await screen.findByRole("img", { name: "Browser page" });
      sendText("sent");
      sendText("queued");
      await waitFor(() => expect(gate.requests).toHaveLength(1));
      const activate = (active: boolean) => {
        if (action === "deactivate") rerender(paneView(active));
        else {
          Object.defineProperty(document, "visibilityState", {
            configurable: true,
            value: active ? "visible" : "hidden",
          });
          fireEvent(document, new Event("visibility" + "change"));
        }
      };
      activate(false);
      expect(sinkByName()).toBeDisabled();
      await waitForFrameInterest(false);
      activate(true);
      await waitForFrameInterest();
      expect(sinkByName()).toBeDisabled();
      clickInFrame();
      let decode: () => void = () => undefined;
      decoder.decode.mockImplementationOnce(
        () =>
          new Promise<void>((r) => {
            decode = r;
          }),
      );
      bus.frame(browserFrame({ spatial_revision: "resumed" }));
      await waitFor(() => expect(decoder.decode).toHaveBeenCalledTimes(2));
      clickInFrame();
      gate.release();
      decode();
      await waitFor(() => expect(sinkByName()).toBeEnabled());
      clickInFrame();
      await waitFor(() => expect(gate.requests).toHaveLength(2));
      expect(gate.requests).toMatchObject([
        { text: "sent" },
        { spatial_revision: "resumed", x: 400, y: 200 },
      ]);
    },
  );

  it.each(["displayed", "next"])(
    "routes only while the displayed proof still matches bus receipt (%s)",
    async (next) => {
      controlledFrames();
      const gate = inputGate();
      gate.release();
      renderBrowser(paneView(true));
      await waitForFrameInterest();
      bus.frame(browserFrame({ spatial_revision: "displayed" }));
      const image = await screen.findByRole("img", { name: "Browser page" });
      let decode: () => void = () => undefined;
      decoder.decode.mockImplementationOnce(
        () =>
          new Promise<void>((r) => {
            decode = r;
          }),
      );
      bus.frame(browserFrame({ spatial_revision: next }));
      await waitFor(() => expect(decoder.decode).toHaveBeenCalledTimes(2));
      expect(image).toBeInTheDocument();
      const bounds = clickInFrame();
      if (next === "displayed") {
        await waitFor(() => expect(gate.requests).toHaveLength(1));
      } else {
        fireEvent.wheel(image, { clientX: 400, clientY: 200, deltaY: 100 });
        expect(bounds).not.toHaveBeenCalled();
      }
      decode();
      await waitFor(() => expect(image).not.toBeInTheDocument());
      clickInFrame();
      await waitFor(() =>
        expect(gate.requests.map((r) => r.spatial_revision)).toEqual(
          next === "displayed" ? ["displayed", "displayed"] : ["next"],
        ),
      );
    },
  );

  it("waits for the old resize on reopen, then only accepts the current viewport", async () => {
    controlledFrames();
    const { requests, release } = inputGate();
    release();
    let width = 800;
    Object.defineProperty(HTMLElement.prototype, "clientWidth", {
      configurable: true,
      get: () => width,
    });
    let unblock: () => void = () => undefined;
    const waiting = new Promise<void>((r) => {
      unblock = r;
    });
    const sizes: number[] = [];
    server.use(
      http.post("*/v1/browser/project/resize", async ({ request }) => {
        sizes.push(((await request.json()) as { width: number }).width);
        if (sizes.length === 2) await waiting;
        return HttpResponse.json({ applied: true });
      }),
    );
    const { rerender, unmount } = renderBrowser(paneView(true));
    await waitForFrameInterest();
    bus.frame(browserFrame());
    await screen.findByRole("img");
    width = 700;
    fireEvent(window, new Event("resize"));
    await waitFor(() => expect(sizes).toEqual([800, 700]));
    expect(sinkByName()).toBeDisabled();
    clickInFrame();
    rerender(paneView(false));
    unmount();
    width = 600;
    renderBrowser(paneView(true));
    // Wait for the newly mounted view's first measurement to complete.
    await screen.findByRole("textbox", { name: "Address" });
    expect(bus.has(frameKey)).toBe(false);
    expect(sizes).toEqual([800, 700]);
    unblock();
    await waitForFrameInterest();
    expect(sizes).toEqual([800, 700, 600]);
    bus.frame(browserFrame());
    await act(async () => {
      await new Promise((resolve) =>
        requestAnimationFrame(() => resolve(undefined)),
      );
    });
    expect(decoder.decode).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("img")).not.toBeInTheDocument();
    bus.frame(
      browserFrame({
        viewport: { width: 600, height: 400, device_scale_factor: 1 },
        spatial_revision: "current",
      }),
    );
    await screen.findByRole("img");
    clickInFrame();
    await waitFor(() =>
      expect(requests).toMatchObject([
        { spatial_revision: "current", x: 300, y: 200 },
      ]),
    );
  });

  it("uses the tool-controlled viewport when a resize explicitly yields to a tool", async () => {
    controlledFrames();
    const { requests, release } = inputGate();
    release();
    server.use(
      http.post("*/v1/browser/project/resize", () =>
        HttpResponse.json({
          applied: false,
          reason: "tool_viewport_override_active",
        }),
      ),
    );
    renderBrowser(paneView(true));
    await waitForFrameInterest();
    bus.frame(
      browserFrame({
        viewport: { width: 640, height: 320, device_scale_factor: 2 },
      }),
    );
    await screen.findByRole("img");
    clickInFrame();
    await waitFor(() => expect(requests).toMatchObject([{ x: 320, y: 160 }]));
  });

  it("reconciles mounted tool viewport entry, a superseded ack, and removal via active-tab bus status", async () => {
    controlledFrames();
    const input = inputGate();
    input.release();
    const view = renderBrowser(paneView(true));
    const resizes: unknown[] = [];
    const replies: ((override: boolean) => void)[] = [];
    server.use(
      http.post("*/v1/browser/project/resize", async ({ request }) => {
        resizes.push(await request.json());
        if (resizes.length === 1) return HttpResponse.json({ applied: true });
        const override = await new Promise<boolean>((resolve) =>
          replies.push(resolve),
        );
        return HttpResponse.json(
          override
            ? { applied: false, reason: "tool_viewport_override_active" }
            : { applied: true },
        );
      }),
    );
    const status = (overridden: boolean, activeTab = "tab-b") => ({
      ...liveStatus,
      active_tab: activeTab,
      tool_viewport_override: overridden,
    });
    const toolViewport = { width: 640, height: 320, device_scale_factor: 2 };
    const frameForTool = (spatial_revision: string) =>
      browserFrame({ viewport: toolViewport, spatial_revision });
    const observeStatus = async (overridden: boolean, activeTab = "tab-b") => {
      bus.status(status(overridden, activeTab));
      await waitFor(() =>
        expect(selectProjectBrowserStatus(view.store.getState())).toMatchObject(
          { active_tab: activeTab, tool_viewport_override: overridden },
        ),
      );
    };
    await waitForFrameInterest();
    bus.frame(browserFrame({ spatial_revision: "pane" }));
    const pane = await screen.findByRole("img", { name: "Browser page" });
    await observeStatus(true, "tab-a");
    bus.frame(frameForTool("tool"));
    await screen.findByText(spatialHint);
    expect(pane).toBeInTheDocument();
    expect(clickInFrame()).not.toHaveBeenCalled();
    expect(resizes).toHaveLength(1);

    await observeStatus(true);
    await waitFor(() => expect(replies).toHaveLength(1));
    expect(pane).toBeInTheDocument();
    expect(clickInFrame()).not.toHaveBeenCalled();
    replies[0](true);
    await waitFor(() => expect(pane).not.toBeInTheDocument());
    const tool = screen.getByRole("img", { name: "Browser page" });
    clickInFrame();
    await waitFor(() =>
      expect(input.requests).toMatchObject([
        { kind: "click", spatial_revision: "tool", x: 320, y: 160 },
      ]),
    );

    await observeStatus(false);
    await waitFor(() => expect(replies).toHaveLength(2));
    bus.frame(frameForTool("untrusted-during-removal"));
    await screen.findByText(spatialHint);
    expect(clickInFrame()).not.toHaveBeenCalled();
    await observeStatus(true);
    replies[1](false);
    await waitFor(() => expect(replies).toHaveLength(3));
    await observeStatus(false);
    bus.frame(browserFrame({ spatial_revision: "pane-restored" }));
    await screen.findByText(spatialHint);
    replies[2](true);
    await waitFor(() => expect(replies).toHaveLength(4));
    expect(tool).toBeInTheDocument();
    expect(clickInFrame()).not.toHaveBeenCalled();
    replies[3](false);
    await waitFor(() => expect(tool).not.toBeInTheDocument());
    clickInFrame();
    await waitFor(() =>
      expect(input.requests).toMatchObject([
        { kind: "click", spatial_revision: "tool" },
        { kind: "click", spatial_revision: "pane-restored", x: 400, y: 200 },
      ]),
    );
    bus.frame(frameForTool("ordinary-mismatch"));
    await screen.findByText(spatialHint);
    expect(clickInFrame()).not.toHaveBeenCalled();
    expect(resizes).toEqual(Array.from({ length: 5 }, () => resizes[0]));
    expect(input.requests).toHaveLength(2);
  });

  it("retries a failed or contrary viewport result only on fresh scoped intent under the same status", async () => {
    controlledFrames();
    const input = inputGate();
    input.release();
    const resizes: unknown[] = [];
    type ResizeReply = ReturnType<typeof HttpResponse.json>;
    const reply: ((response: ResizeReply) => void)[] = [];
    server.use(
      http.post("*/v1/browser/project/resize", async ({ request }) => {
        resizes.push(await request.json());
        return resizes.length === 1
          ? HttpResponse.json({ applied: true })
          : new Promise<ResizeReply>((resolve) => reply.push(resolve));
      }),
    );
    const { store } = renderBrowser(paneView(true));
    const applied = () => HttpResponse.json({ applied: true });
    const overridden = () =>
      HttpResponse.json({
        applied: false,
        reason: "tool_viewport_override_active",
      });
    const status = (
      override: boolean,
      activeTab = "tab-b",
      title = "Example B",
    ) => ({
      ...liveStatus,
      active_tab: activeTab,
      tool_viewport_override: override,
      tabs: liveStatus.tabs.map((tab) =>
        tab.tab_id === "tab-b" ? { ...tab, title } : tab,
      ),
    });
    const publish = async (
      override: boolean,
      activeTab: string,
      title: string,
    ) => {
      bus.status(status(override, activeTab, title));
      await waitFor(() =>
        expect(selectProjectBrowserStatus(store.getState())).toMatchObject({
          active_tab: activeTab,
          tool_viewport_override: override,
          tabs: [liveStatus.tabs[0], expect.objectContaining({ title })],
        }),
      );
    };
    const pointer = { clientX: 400, clientY: 200 };
    const wake = (image: HTMLElement) => {
      fireEvent.wheel(image, { ...pointer, deltaY: 100 });
    };
    await waitForFrameInterest();
    bus.frame(browserFrame({ spatial_revision: "pane-before" }));
    const before = await screen.findByRole("img", { name: "Browser page" });
    await publish(true, "tab-b", "Entering tool override");
    await waitFor(() => expect(reply).toHaveLength(1));
    reply[0](
      HttpResponse.json({ detail: "Renderer is busy" }, { status: 409 }),
    );
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Could not confirm browser viewport. Renderer is busy",
    );
    await publish(true, "tab-a", "Other active tab");
    wake(before);
    await publish(true, "tab-b", "Still entering tool override");
    expect(resizes).toHaveLength(2);
    expect(input.requests).toEqual([]);

    fireEvent.pointerDown(before, pointer);
    wake(before);
    fireEvent.focus(sinkByName());
    await waitFor(() => expect(reply).toHaveLength(2));
    expect(resizes).toHaveLength(3);
    reply[1](overridden());
    await waitFor(() =>
      expect(screen.queryByRole("alert")).not.toBeInTheDocument(),
    );
    expect(before).toBeInTheDocument();
    expect(clickInFrame()).not.toHaveBeenCalled();
    expect(input.requests).toEqual([]);
    const toolViewport = { width: 640, height: 320, device_scale_factor: 2 };
    bus.frame(
      browserFrame({
        viewport: toolViewport,
        spatial_revision: "tool-current",
      }),
    );
    await waitFor(() => expect(before).not.toBeInTheDocument());
    const tool = screen.getByRole("img", { name: "Browser page" });
    fireEvent.pointerDown(tool, pointer);
    clickInFrame();
    await waitFor(() =>
      expect(input.requests).toMatchObject([
        { kind: "click", spatial_revision: "tool-current", x: 320, y: 160 },
      ]),
    );

    await publish(false, "tab-b", "Removing tool override");
    await waitFor(() => expect(reply).toHaveLength(3));
    reply[2](overridden());
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "The resize response did not match the browser's viewport status.",
    );
    await publish(false, "tab-b", "Still removing tool override");
    expect(resizes).toHaveLength(4);
    bus.frame(browserFrame({ spatial_revision: "pane-restored" }));
    fireEvent.pointerDown(tool, pointer);
    wake(tool);
    await waitFor(() => expect(reply).toHaveLength(4));
    expect(tool).toBeInTheDocument();
    expect(resizes).toEqual(Array.from({ length: 5 }, () => resizes[0]));
    expect(input.requests).toHaveLength(1);
    reply[3](applied());
    await waitFor(() => expect(tool).not.toBeInTheDocument());
    const restored = screen.getByRole("img", { name: "Browser page" });
    fireEvent.pointerUp(restored, pointer);
    expect(clickInFrame()).not.toHaveBeenCalled();
    fireEvent.pointerDown(restored, pointer);
    clickInFrame();
    await waitFor(() =>
      expect(input.requests).toMatchObject([
        { kind: "click", spatial_revision: "tool-current" },
        { kind: "click", spatial_revision: "pane-restored", x: 400, y: 200 },
      ]),
    );
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(resizes).toHaveLength(5);
  });

  it("offers a scoped retry before any fresh paint after a frame gap", async () => {
    controlledFrames();
    const input = inputGate();
    input.release();
    type ResizeReply = ReturnType<typeof HttpResponse.json>;
    const replies: ((response: ResizeReply) => void)[] = [];
    const resizes: unknown[] = [];
    server.use(
      http.post("*/v1/browser/project/resize", async ({ request }) => {
        resizes.push(await request.json());
        return resizes.length === 1
          ? HttpResponse.json({ applied: true })
          : new Promise<ResizeReply>((resolve) => replies.push(resolve));
      }),
    );
    const { store } = renderBrowser(paneView(true));
    const publishStatus = async (activeTab: string, title: string) => {
      bus.status({
        ...liveStatus,
        active_tab: activeTab,
        tool_viewport_override: true,
        tabs: liveStatus.tabs.map((tab) =>
          tab.tab_id === "tab-b" ? { ...tab, title } : tab,
        ),
      });
      await waitFor(() =>
        expect(selectProjectBrowserStatus(store.getState())).toMatchObject({
          active_tab: activeTab,
          tool_viewport_override: true,
          tabs: [liveStatus.tabs[0], expect.objectContaining({ title })],
        }),
      );
    };
    const retry = () =>
      screen.getByRole("button", { name: "Retry browser viewport" });
    const overrideAck = () =>
      HttpResponse.json({
        applied: false,
        reason: "tool_viewport_override_active",
      });
    const toolFrame = (spatial_revision: string) =>
      browserFrame({
        viewport: { width: 640, height: 320, device_scale_factor: 2 },
        spatial_revision,
      });
    await waitForFrameInterest();
    await publishStatus("tab-b", "Tool viewport first seen");
    await waitFor(() => expect(replies).toHaveLength(1));
    replies[0](
      HttpResponse.json({ detail: "Renderer is busy" }, { status: 409 }),
    );
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Could not confirm browser viewport. Renderer is busy",
    );

    const controls = bus.controls.length;
    bus.gap(frameKey);
    await waitFor(() =>
      expect(bus.controls[controls]?.reset).toContainEqual(frameKey),
    );
    await publishStatus("tab-a", "Another tab is active");
    expect(retry()).toBeDisabled();
    fireEvent.click(retry());
    await publishStatus("tab-b", "Same tool viewport");
    expect(retry()).toBeEnabled();
    expect(resizes).toHaveLength(2);
    expect(
      screen.queryByRole("img", { name: "Browser page" }),
    ).not.toBeInTheDocument();
    fireEvent.click(retry());
    fireEvent.click(retry());
    await waitFor(() => expect(replies).toHaveLength(2));
    expect(retry()).toBeDisabled();
    await waitForFrameInterest();
    bus.frame(toolFrame("old-scope"));
    await publishStatus("tab-a", "Viewport retry lost scope");
    expect(retry()).toBeDisabled();
    replies[1](overrideAck());
    await publishStatus("tab-b", "Still the same tool viewport");
    expect(retry()).toBeEnabled();
    expect(resizes).toHaveLength(3);
    expect(decoder.decode).not.toHaveBeenCalled();
    expect(input.requests).toEqual([]);

    let finishDecode: () => void = () => {
      throw new Error("decode not held");
    };
    decoder.decode.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          finishDecode = resolve;
        }),
    );
    bus.frame(toolFrame("proven"));
    fireEvent.click(retry());
    await waitFor(() => expect(replies).toHaveLength(3));
    expect(decoder.decode).not.toHaveBeenCalled();
    expect(
      screen.queryByRole("img", { name: "Browser page" }),
    ).not.toBeInTheDocument();
    replies[2](overrideAck());
    await waitFor(() => expect(decoder.decode).toHaveBeenCalledTimes(1));
    expect(
      screen.queryByRole("img", { name: "Browser page" }),
    ).not.toBeInTheDocument();
    expect(input.requests).toEqual([]);
    finishDecode();
    await screen.findByRole("img", { name: "Browser page" });
    clickInFrame();
    await waitFor(() =>
      expect(input.requests).toMatchObject([
        { kind: "click", spatial_revision: "proven", x: 320, y: 160 },
      ]),
    );
    expect(resizes).toEqual(Array.from({ length: 4 }, () => resizes[0]));
    expect(bus.opens).toHaveLength(1);
  });

  it.each(["gap", "scope loss"] as const)(
    "offers explicit retry when %s interrupts the first viewport attempt before paint",
    async (interruption) => {
      controlledFrames();
      const input = inputGate();
      input.release();
      type ResizeReply = ReturnType<typeof HttpResponse.json>;
      const replies: ((response: ResizeReply) => void)[] = [];
      const resizes: unknown[] = [];
      server.use(
        http.post("*/v1/browser/project/resize", async ({ request }) => {
          resizes.push(await request.json());
          return resizes.length === 1
            ? HttpResponse.json({ applied: true })
            : new Promise<ResizeReply>((resolve) => replies.push(resolve));
        }),
      );
      const { store } = renderBrowser(paneView(true));
      const publishStatus = async (activeTab: string, title: string) => {
        bus.status({
          ...liveStatus,
          active_tab: activeTab,
          tool_viewport_override: true,
          tabs: liveStatus.tabs.map((tab) =>
            tab.tab_id === "tab-b" ? { ...tab, title } : tab,
          ),
        });
        await waitFor(() =>
          expect(selectProjectBrowserStatus(store.getState())).toMatchObject({
            active_tab: activeTab,
            tool_viewport_override: true,
            tabs: [liveStatus.tabs[0], expect.objectContaining({ title })],
          }),
        );
      };
      const ack = () =>
        HttpResponse.json({
          applied: false,
          reason: "tool_viewport_override_active",
        });
      await waitForFrameInterest();
      await publishStatus("tab-b", "Override pending");
      await waitFor(() => expect(replies).toHaveLength(1));
      if (interruption === "gap") {
        const controls = bus.controls.length;
        bus.gap(frameKey);
        await waitFor(() =>
          expect(bus.controls[controls]?.reset).toContainEqual(frameKey),
        );
      } else {
        await publishStatus("tab-a", "Scope lost before first response");
      }
      await publishStatus("tab-b", "Same override after interruption");
      const frame = browserFrame({
        spatial_revision: "after-interruption",
        viewport: { width: 640, height: 320, device_scale_factor: 2 },
      });
      bus.frame(frame);
      await waitFor(() =>
        expect(
          store.getState().eventBus.byKey[topicKeyId(frameKey)],
        ).toMatchObject({ ready: true }),
      );
      expect(decoder.decode).not.toHaveBeenCalled();
      expect(input.requests).toEqual([]);
      expect(resizes).toHaveLength(2);
      const retry = await screen
        .findByRole("button", { name: "Retry browser viewport" })
        .catch((error: unknown) => {
          replies[0](ack());
          throw error;
        });
      expect(retry).toBeEnabled();
      fireEvent.click(retry);
      fireEvent.click(retry);
      expect(retry).toBeDisabled();
      expect(resizes).toHaveLength(2);
      replies[0](ack());
      await waitFor(() => expect(replies).toHaveLength(2));
      expect(decoder.decode).not.toHaveBeenCalled();
      expect(
        screen.queryByRole("img", { name: "Browser page" }),
      ).not.toBeInTheDocument();

      let finishDecode: () => void = () => {
        throw new Error("decode not held");
      };
      decoder.decode.mockImplementationOnce(
        () =>
          new Promise<void>((resolve) => {
            finishDecode = resolve;
          }),
      );
      replies[1](ack());
      await waitFor(() => expect(decoder.decode).toHaveBeenCalledTimes(1));
      expect(
        screen.queryByRole("img", { name: "Browser page" }),
      ).not.toBeInTheDocument();
      expect(input.requests).toEqual([]);
      finishDecode();
      await screen.findByRole("img", { name: "Browser page" });
      clickInFrame();
      await waitFor(() =>
        expect(input.requests).toMatchObject([
          {
            kind: "click",
            spatial_revision: "after-interruption",
            x: 320,
            y: 160,
          },
        ]),
      );
      expect(resizes).toEqual(Array.from({ length: 3 }, () => resizes[0]));
    },
  );

  it("surfaces an uncertain gesture error without replaying or requesting another stream", async () => {
    controlledFrames();
    let inputs = 0;
    let release: () => void = () => undefined;
    const gate = new Promise<void>((r) => {
      release = r;
    });
    server.use(
      http.post("*/v1/browser/project/input", async () => {
        inputs++;
        await gate;
        return HttpResponse.json(
          { detail: "the input may have been applied" },
          { status: 502 },
        );
      }),
    );
    renderBrowser(paneView(true));
    await waitForFrameInterest();
    bus.frame(browserFrame());
    await screen.findByRole("img");
    clickInFrame();
    clickInFrame();
    await waitFor(() => expect(inputs).toBe(1));
    bus.frame(browserFrame({ url: "https://example.test/next" }));
    await waitFor(() =>
      expect(screen.getByRole("textbox", { name: "Address" })).toHaveValue(
        "https://example.test/next",
      ),
    );
    const controls = bus.controls.length;
    release();
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "the input may have been applied",
    );
    bus.frame(browserFrame({ url: "https://example.test/after-error" }));
    await waitFor(() =>
      expect(screen.getByRole("textbox", { name: "Address" })).toHaveValue(
        "https://example.test/after-error",
      ),
    );
    expect(inputs).toBe(1);
    expect(bus.controls).toHaveLength(controls);
    expect(screen.getByRole("alert")).toHaveTextContent(
      "the input may have been applied",
    );
  });
  it("keeps pixels through navigation and uses the next bus status and frame", async () => {
    const { resizes } = controlledFrames();
    let releaseNavigate: () => void = () => undefined;
    const navigationGate = new Promise<void>((resolve) => {
      releaseNavigate = resolve;
    });
    let navigations = 0;
    server.use(
      http.post("*/v1/browser/project/navigate", async () => {
        navigations++;
        await navigationGate;
        return HttpResponse.json({ ...liveStatus, busy: true, tabs: [] });
      }),
    );
    const { store } = renderBrowser(<ProjectBrowserTabSurface tabId="tab-b" />);
    await waitForFrameInterest();
    bus.frame(browserFrame({ spatial_revision: "before-nav" }));
    const image = await screen.findByRole("img", { name: "Browser page" });
    const controls = bus.controls.length;
    const reload = screen.getByRole("button", { name: "Reload" });
    fireEvent.click(reload);
    await waitFor(() => expect(navigations).toBe(1));
    expect(reload).toBeDisabled();
    expect(image).toBeInTheDocument();
    bus.status({ ...liveStatus, busy: true, tabs: [] });
    await waitFor(() =>
      expect(selectProjectBrowserStatus(store.getState())?.busy).toBe(true),
    );
    releaseNavigate();
    await waitFor(() =>
      expect(
        Object.values(store.getState().browserApi.mutations).some(
          (m) =>
            m?.endpointName === "projectBrowserNavigate" &&
            m.status === QueryStatus.fulfilled,
        ),
      ).toBe(true),
    );
    expect(reload).toBeDisabled();
    expect(image).toBeInTheDocument();
    bus.status(liveStatus);
    await waitFor(() => expect(reload).toBeEnabled());
    expect(sinkByName()).toBeDisabled();
    await act(async () => {
      bus.frame(browserFrame({ spatial_revision: "before-nav" }));
      await new Promise<void>((resolve) =>
        requestAnimationFrame(() => resolve()),
      );
    });
    expect(sinkByName()).toBeDisabled();
    bus.frame(
      browserFrame({
        url: "https://example.test/reloaded",
        spatial_revision: "after-nav",
      }),
    );
    await waitFor(() => expect(image).not.toBeInTheDocument());
    expect(sinkByName()).toBeEnabled();
    expect(bus.controls).toHaveLength(controls);
    expect(resizes).toHaveLength(1);
  });

  it("drops frame interest on document hide, pane deactivation and unmount", async () => {
    controlledFrames();
    const { rerender, unmount } = renderBrowser(paneView(true));
    await waitForFrameInterest();
    const setVisibility = (value: string) => {
      Object.defineProperty(document, "visibilityState", {
        configurable: true,
        value,
      });
      fireEvent(document, new Event("visibility" + "change"));
    };
    setVisibility("hidden");
    await waitForFrameInterest(false);
    setVisibility("visible");
    await waitForFrameInterest();
    rerender(paneView(false));
    await waitForFrameInterest(false);
    rerender(paneView(true));
    await waitForFrameInterest();
    unmount();
    await waitForFrameInterest(false);
    expect(bus.opens).toHaveLength(1);
  });

  it("drops the old runtime's decoded frame and cannot revive a terminally closed tab", async () => {
    const { resizes } = controlledFrames();
    const { store } = renderBrowser(<ProjectBrowserTabSurface tabId="tab-b" />);
    await waitForFrameInterest();
    bus.frame(browserFrame());
    const src = (
      await screen.findByRole("img", { name: "Browser page" })
    ).getAttribute("src");
    bus.status({ ...liveStatus, runtime_id: "runtime-b" });
    await waitFor(() =>
      expect(selectProjectBrowserStatus(store.getState())?.runtime_id).toBe(
        "runtime-b",
      ),
    );
    await waitFor(() => expect(resizes).toHaveLength(2));
    await waitForFrameInterest();
    expect(resizes[1]).toMatchObject({ runtime_id: "runtime-b" });
    expect(decoder.revoke).toHaveBeenCalledWith(src);
    expect(screen.queryByRole("img")).not.toBeInTheDocument();
    bus.frame(browserFrame({ runtime_id: "runtime-b" }));
    await screen.findByRole("img", { name: "Browser page" });
    const gate = inputGate();
    sendText("already dispatched");
    await waitFor(() => expect(gate.requests).toHaveLength(1));
    bus.topicError(frameKey, "not_found");
    await screen.findByRole("heading", { name: "This browser tab is closed" });
    await waitForFrameInterest(false);
    expect(screen.queryByRole("img")).not.toBeInTheDocument();
    expect(decoder.revoke).toHaveBeenCalledTimes(2);
    gate.release();
    bus.status({
      ...inputStatus(inputHealth(900)),
      runtime_id: "runtime-b",
      tabs: [],
    });
    await waitFor(() =>
      expect(selectProjectBrowserStatus(store.getState())?.tabs).toHaveLength(
        0,
      ),
    );
    bus.status({ ...inputStatus(inputHealth(901)), runtime_id: "runtime-b" });
    await waitFor(() =>
      expect(selectProjectBrowserStatus(store.getState())?.tabs).toHaveLength(
        2,
      ),
    );
    expect(screen.getByText("This browser tab is closed")).toBeInTheDocument();
    expect(bus.has(frameKey)).toBe(false);
  });

  it("resizes on mount and observation without waiting for any stream frame", async () => {
    const { resizes } = controlledFrames();
    let notify: (w: number, h: number) => void = () => {
      throw new Error("not observing");
    };
    const observer = vi
      .spyOn(globalThis, "ResizeObserver")
      .mockImplementation((cb) => {
        const instance = {
          observe: vi.fn(),
          disconnect: vi.fn(),
          unobserve: vi.fn(),
        };
        notify = (w, h) =>
          cb(
            [{ contentRect: { width: w, height: h } } as ResizeObserverEntry],
            instance,
          );
        return instance;
      });
    renderBrowser(<ProjectBrowserTabSurface tabId="tab-b" />);
    await waitFor(() =>
      expect(resizes).toEqual([
        {
          width: 800,
          height: 400,
          tab_id: "tab-b",
          runtime_id: "runtime-a",
          device_scale_factor: 1,
        },
      ]),
    );
    expect(observer).toHaveBeenCalled();
    await waitForFrameInterest();
    notify(601, 317);
    notify(777, 355);
    await waitFor(() =>
      expect(resizes[resizes.length - 1]).toEqual({
        runtime_id: "runtime-a",
        device_scale_factor: 1,
        width: 777,
        height: 355,
        tab_id: "tab-b",
      }),
    );
    await waitForFrameInterest();
    expect(bus.opens).toHaveLength(1);
  });

  it("decodes one frame at a time, drops superseded frames and keeps only good pixels", async () => {
    controlledFrames();
    let release: () => void = () => {
      throw new Error("not decoding");
    };
    const { decode } = decoder;
    decode.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          release = resolve;
        }),
    );
    const { unmount } = renderBrowser(
      <ProjectBrowserTabSurface tabId="tab-b" />,
    );
    await waitForFrameInterest();
    bus.frame(browserFrame({ url: "https://example.test/first" }));
    await waitFor(() => expect(decode).toHaveBeenCalledTimes(1));
    for (let i = 0; i < 12; i++)
      bus.frame(browserFrame({ url: `https://example.test/frame-${i}` }));
    expect(decode).toHaveBeenCalledTimes(1);
    release();
    await waitFor(() =>
      expect(screen.getByRole("textbox", { name: "Address" })).toHaveValue(
        "https://example.test/frame-11",
      ),
    );
    expect(decode).toHaveBeenCalledTimes(2);
    expect(decoder.create).toHaveBeenCalledTimes(2);
    expect(decoder.revoke).toHaveBeenCalledTimes(1);
    const goodSrc = screen
      .getByRole("img", { name: "Browser page" })
      .getAttribute("src");
    await waitForFrameInterest();
    decode.mockRejectedValueOnce(new Error("bad JPEG"));
    bus.frame(browserFrame({ url: "https://example.test/corrupt" }));
    await screen.findByText("Could not decode browser frame");
    expect(screen.getByRole("img", { name: "Browser page" })).toHaveAttribute(
      "src",
      goodSrc,
    );
    expect(decoder.revoke).toHaveBeenCalledTimes(2);
    unmount();
    expect(decoder.revoke).toHaveBeenCalledWith(goodSrc);
    expect(decoder.revoke).toHaveBeenCalledTimes(3);
  });
});

function HintSubscriber() {
  useProjectBrowserAutoOpen();
  return null;
}

const stopped = {
  project_id: "test-project",
  running: false,
  connected: false,
  tabs: [],
};

describe("Project browser tab surface after a restart or a hint", () => {
  it("does not show a hinted tab as closed while a fresher status is pending", async () => {
    controlledFrames(stopped);
    bus.frame(browserFrame());
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const { store } = renderBrowser(<HintSubscriber />, {
      preloadedState: { chat },
    });
    store.dispatch(openTab(`chat:${chatId}`));
    await waitFor(() =>
      expect(selectProjectBrowserStatus(store.getState())?.running).toBe(false),
    );
    store.dispatch(
      applyChatEvent({
        chat_id: chatId,
        seq: "1",
        type: "message_added",
        index: 0,
        message: {
          role: "tool",
          tool_call_id: "call-1",
          content: "done",
          browser_project: {
            open_browser_tab: true,
            runtime_id: "runtime-a",
            tab_id: "tab-b",
            tab_name: null,
          },
        } as never,
      }),
    );
    expect(selectBrowserViewOwners(store.getState())).toEqual({
      "tab-b": chatId,
    });
    renderBrowser(<ProjectBrowserTabSurface tabId="tab-b" />, { store });
    expect(
      screen.queryByRole("heading", { name: "This browser tab is closed" }),
    ).not.toBeInTheDocument();
    bus.status(liveStatus);
    expect(
      await screen.findByRole("img", { name: "Browser page" }),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("heading", { name: "This browser tab is closed" }),
    ).not.toBeInTheDocument();
  });

  it("uses the existing status projection when another view mounts", async () => {
    controlledFrames();
    bus.frame(browserFrame());
    const { store } = renderBrowser(<HintSubscriber />);
    await waitFor(() =>
      expect(selectProjectBrowserStatus(store.getState())?.running).toBe(true),
    );
    const controlsBefore = bus.controls.length;
    renderBrowser(<ProjectBrowserTabSurface tabId="tab-b" />, { store });
    await screen.findByRole("img", { name: "Browser page" });
    expect(bus.opens).toHaveLength(1);
    expect(bus.controls.slice(controlsBefore)).toEqual([
      expect.objectContaining({
        replace: [expect.objectContaining(browserStatusKey), frameKey],
      }),
    ]);
  });

  it("opens a live browser tab for the owning chat from the closed state", async () => {
    let starts = 0;
    const tabRequests: unknown[] = [];
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const runningStatus = () => ({
      ...liveStatus,
      tabs: [{ ...liveStatus.tabs[0], tab_id: "tab-new", last_chat: chatId }],
    });
    configureBus(stopped);
    server.use(
      http.post("*/v1/browser/project/start", () => {
        starts += 1;
        return HttpResponse.json({ ...liveStatus, tabs: [] });
      }),
      http.post("*/v1/browser/project/tab", async ({ request }) => {
        tabRequests.push(await request.json());
        bus.status(runningStatus());
        return HttpResponse.json({
          ...runningStatus(),
          new_tab_id: "tab-new",
        });
      }),
    );
    const { store } = renderBrowser(
      <ProjectBrowserTabSurface tabId="tab-dead" />,
      {
        preloadedState: { chat },
      },
    );
    store.dispatch(openTab(`chat:${chatId}`));
    store.dispatch(showBrowserTabForChat({ chatId, tabId: "tab-dead" }));
    await screen.findByRole("heading", { name: "This browser tab is closed" });
    fireEvent.click(
      screen.getByRole("button", { name: "Open browser for this chat" }),
    );
    await waitFor(() =>
      expect(selectBrowserViewOwners(store.getState())).toEqual({
        "tab-new": chatId,
      }),
    );
    expect(starts).toBe(1);
    expect(tabRequests).toEqual([{ op: "new", chat_id: chatId }]);
  });
});

const hintFor = (chatId: string, tabId: string) =>
  applyChatEvent({
    chat_id: chatId,
    seq: "1",
    type: "message_added",
    index: 0,
    message: {
      role: "tool",
      tool_call_id: "call-1",
      content: "done",
      browser_project: {
        open_browser_tab: true,
        runtime_id: "runtime-a",
        tab_id: tabId,
        tab_name: null,
      },
    } as never,
  });

describe("Project browser tab surface: review round 4", () => {
  it.each([
    [
      "start",
      stopped,
      { start: { status: 500, detail: "Chrome is not installed" } },
      "Chrome is not installed",
    ],
    [
      "tab",
      stopped,
      { tab: { status: 409, detail: "Too many browser tabs" } },
      "Too many browser tabs",
    ],
  ] as const)(
    "keeps the closed pane and shows the %s failure when reopening",
    async (_label, statusBody, failures, detail) => {
      configureBus(statusBody);
      server.use(
        http.post("*/v1/browser/project/start", () =>
          "start" in failures
            ? HttpResponse.json(
                { detail: failures.start.detail },
                { status: failures.start.status },
              )
            : HttpResponse.json({ ...liveStatus, tabs: [] }),
        ),
        http.post("*/v1/browser/project/tab", () =>
          "tab" in failures
            ? HttpResponse.json(
                { detail: failures.tab.detail },
                { status: failures.tab.status },
              )
            : HttpResponse.json(liveStatus),
        ),
      );
      const chat = createDefaultChatState();
      const chatId = chat.current_thread_id;
      const { store } = renderBrowser(
        <ProjectBrowserTabSurface tabId="tab-dead" />,
        {
          preloadedState: { chat },
        },
      );
      store.dispatch(openTab(`chat:${chatId}`));
      store.dispatch(showBrowserTabForChat({ chatId, tabId: "tab-dead" }));
      await screen.findByRole("heading", {
        name: "This browser tab is closed",
      });
      fireEvent.click(
        screen.getByRole("button", { name: "Open browser for this chat" }),
      );
      expect(await screen.findByRole("alert")).toHaveTextContent(detail);
      expect(selectBrowserViewOwners(store.getState())).toEqual({
        "tab-dead": chatId,
      });
      expect(
        screen.getByRole("heading", { name: "This browser tab is closed" }),
      ).toBeInTheDocument();
    },
  );

  it("settles an unconfirmed hint locally without requesting browser status", async () => {
    configureBus(stopped);
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const { store } = renderBrowser(<HintSubscriber />, {
      preloadedState: { chat },
    });
    await waitFor(() =>
      expect(selectProjectBrowserStatus(store.getState())?.running).toBe(false),
    );
    const count = bus.controls.length;
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    try {
      store.dispatch(openTab(`chat:${chatId}`));
      act(() => {
        store.dispatch(hintFor(chatId, "tab-b"));
      });
      renderBrowser(<ProjectBrowserTabSurface tabId="tab-b" />, { store });
      expect(
        screen.queryByRole("heading", { name: "This browser tab is closed" }),
      ).not.toBeInTheDocument();
      await act(async () => {
        await vi.advanceTimersByTimeAsync(10_000);
      });
      expect(
        screen.getByRole("heading", { name: "This browser tab is closed" }),
      ).toBeInTheDocument();
      expect(
        screen.getByRole("button", { name: "Open browser for this chat" }),
      ).toBeInTheDocument();
      expect(bus.controls).toHaveLength(count);
    } finally {
      vi.useRealTimers();
    }
  });

  it("ignores the status of a mutation that was already running when the hint arrived", async () => {
    let releaseNavigate: () => void = () => undefined;
    const navigateGate = new Promise<void>((resolve) => {
      releaseNavigate = resolve;
    });
    const before = { ...liveStatus, tabs: [liveStatus.tabs[0]] };
    controlledFrames(before);
    bus.frame(browserFrame());
    server.use(
      http.post("*/v1/browser/project/navigate", async () => {
        await navigateGate;
        return HttpResponse.json(before);
      }),
    );
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const { store } = renderBrowser(<HintSubscriber />, {
      preloadedState: { chat },
    });
    store.dispatch(openTab(`chat:${chatId}`));
    await waitFor(() =>
      expect(selectProjectBrowserStatus(store.getState())?.tabs).toHaveLength(
        1,
      ),
    );
    const navigation = store.dispatch(
      browserApi.endpoints.projectBrowserNavigate.initiate({
        op: "reload",
        tab_id: "tab-a",
      }),
    );
    store.dispatch(hintFor(chatId, "tab-b"));
    renderBrowser(<ProjectBrowserTabSurface tabId="tab-b" />, { store });
    releaseNavigate();
    await navigation;
    expect(selectBrowserTabAwaitingStatus(store.getState(), "tab-b")).toBe(
      true,
    );
    expect(
      screen.queryByRole("heading", { name: "This browser tab is closed" }),
    ).not.toBeInTheDocument();
    bus.status(liveStatus);
    expect(
      await screen.findByRole("img", { name: "Browser page" }),
    ).toBeInTheDocument();
  });
});

describe("Project browser tab surface: review round 5", () => {
  it("keeps a dead view in a running browser and shows the failure of reopening it", async () => {
    let requests = 0;
    let releaseTab: () => void = () => undefined;
    const tabGate = new Promise<void>((resolve) => {
      releaseTab = resolve;
    });
    configureBus({ ...liveStatus, tabs: [] });
    server.use(
      http.post("*/v1/browser/project/tab", async () => {
        requests++;
        await tabGate;
        return HttpResponse.json(
          { detail: "Too many browser tabs" },
          { status: 409 },
        );
      }),
    );
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const { store } = renderBrowser(
      <ProjectBrowserTabSurface tabId="tab-dead" />,
      {
        preloadedState: { chat },
      },
    );
    store.dispatch(openTab(`chat:${chatId}`));
    store.dispatch(showBrowserTabForChat({ chatId, tabId: "tab-dead" }));
    await screen.findByRole("heading", { name: "This browser tab is closed" });
    expect(selectBrowserViewOwners(store.getState())).toEqual({
      "tab-dead": chatId,
    });
    fireEvent.click(
      screen.getByRole("button", { name: "Open browser for this chat" }),
    );
    await waitFor(() => expect(requests).toBe(1));
    bus.status({ ...liveStatus, tabs: [] });
    expect(selectBrowserViewOwners(store.getState())).toEqual({
      "tab-dead": chatId,
    });
    releaseTab();
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Too many browser tabs",
    );
    expect(selectBrowserViewOwners(store.getState())).toEqual({
      "tab-dead": chatId,
    });
  });

  it("confirms a hint for an unmounted view on a status snapshot listing it", async () => {
    controlledFrames({ ...liveStatus, tabs: [] });
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const { store } = renderBrowser(<HintSubscriber />, {
      preloadedState: { chat },
    });
    await waitFor(() =>
      expect(selectProjectBrowserStatus(store.getState())?.tabs).toEqual([]),
    );
    store.dispatch(openTab(`chat:${chatId}`));
    store.dispatch(hintFor(chatId, "tab-b"));
    expect(selectBrowserTabAwaitingStatus(store.getState(), "tab-b")).toBe(
      true,
    );
    bus.status({ ...liveStatus, tabs: [liveStatus.tabs[0]] });
    await waitFor(() =>
      expect(selectProjectBrowserStatus(store.getState())?.tabs).toHaveLength(
        1,
      ),
    );
    expect(selectBrowserTabAwaitingStatus(store.getState(), "tab-b")).toBe(
      true,
    );
    bus.status(liveStatus);
    await waitFor(() =>
      expect(selectBrowserTabAwaitingStatus(store.getState(), "tab-b")).toBe(
        false,
      ),
    );
  });
});

describe("Project browser tab surface: review round 6", () => {
  it("runs one show at a time for a chat across the closed view and the composer toggle", async () => {
    let starts = 0;
    const tabRequests: unknown[] = [];
    let releaseStart: () => void = () => undefined;
    const startGate = new Promise<void>((resolve) => {
      releaseStart = resolve;
    });
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    configureBus(stopped);
    server.use(
      http.post("*/v1/browser/project/start", async () => {
        starts += 1;
        await startGate;
        return HttpResponse.json({ ...liveStatus, tabs: [] });
      }),
      http.post("*/v1/browser/project/tab", async ({ request }) => {
        tabRequests.push(await request.json());
        return HttpResponse.json({
          ...liveStatus,
          tabs: [
            { ...liveStatus.tabs[0], tab_id: "tab-new", last_chat: chatId },
          ],
          new_tab_id: "tab-new",
        });
      }),
    );
    const { store } = renderBrowser(
      <>
        <ProjectBrowserTabSurface tabId="tab-dead" />
        <BrowserToggleButton chatId={chatId} />
      </>,
      { preloadedState: { chat } },
    );
    store.dispatch(openTab(`chat:${chatId}`));
    store.dispatch(showBrowserTabForChat({ chatId, tabId: "tab-dead" }));
    await screen.findByRole("heading", { name: "This browser tab is closed" });
    fireEvent.click(
      screen.getByRole("button", { name: "Open browser for this chat" }),
    );
    await waitFor(() => expect(starts).toBe(1));
    expect(screen.getByRole("button", { name: "Show browser" })).toBeDisabled();
    fireEvent.click(screen.getByRole("button", { name: "Show browser" }));
    fireEvent.click(
      screen.getByRole("button", { name: "Open browser for this chat" }),
    );
    releaseStart();
    await waitFor(() =>
      expect(selectBrowserViewOwners(store.getState())).toEqual({
        "tab-new": chatId,
      }),
    );
    expect(starts).toBe(1);
    expect(tabRequests).toEqual([{ op: "new", chat_id: chatId }]);
  });
});
