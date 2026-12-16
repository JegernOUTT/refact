import { QueryStatus } from "@reduxjs/toolkit/query";
import { http, HttpResponse } from "msw";
import { act } from "react-dom/test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  browserEventBus,
  browserFrame,
  browserResourceKey,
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
import {
  browserApi,
  type ProjectBrowserFrame,
} from "../../services/refact/browser";
import { topicKeyId } from "../../services/refact/eventBus/protocol";
import { selectProjectBrowserStatus } from "./browserViews";
import type { AppStore } from "../../app/store";
import { PaneSurfaceActivityProvider } from "../Workspace/PaneHeaderContext";
import { ProjectBrowserTabSurface } from "./ProjectBrowserTabSurface";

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
const liveStatus = {
  project_id: "test-project",
  running: true,
  connected: true,
  runtime_id: "runtime-a",
  active_tab: "tab-a",
  tabs: [
    tab("tab-a", "https://example.test/a", "Example A"),
    tab("tab-b", "https://example.test/b", "Example B"),
  ],
};
const withOverride = (override: boolean) => ({
  ...liveStatus,
  tabs: [
    liveStatus.tabs[0],
    { ...liveStatus.tabs[1], tool_viewport_override: override },
  ],
});
const health = (revision: number) => ({
  state: "ready",
  reason: null,
  pending_events: 0,
  oldest_pending_ms: null,
  revision,
  connection_epoch: 1,
  last_error: null,
});

const WAITING = "Waiting for a fresh browser frame…";
const OTHER_VIEW = "Shown in another view - click to control it here";
const TOOL_VIEWPORT =
  "The agent set this tab's viewport; the pane follows it until the agent resets it";
const TAB_BUSY = "This tab is busy; the pane size will update when it is free";
const RUNTIME_BUSY =
  "The browser is busy; the pane size will update when it is free";
const FOREIGN =
  "This tab was resized elsewhere. Clicking and scrolling are paused until it matches this view.";
const HIDDEN = "The live view is paused while this window is hidden.";
const STALE = "stale browser frame; the input was not sent";
const STALE_HINT = "The page changed; click again";
const TOOL = { width: 1280, height: 720, device_scale_factor: 1 };
const OLD_OWNER = { width: 600, height: 300, device_scale_factor: 1 };
const TAKING = "Taking control of this tab here…";
const BACKGROUND =
  "The live view is paused while this pane is in the background.";
const NO_ROOM = "The browser view has no room to show the page.";
const RESIZING = "Resizing the browser pane…";

type Size = { width: number; height: number; device_scale_factor: number };
type ResizeBody = Size & {
  runtime_id: string;
  tab_id: string;
  viewer_id?: string;
  claim?: boolean;
};
type ReleaseBody = Pick<ResizeBody, "runtime_id" | "tab_id"> & {
  viewer_id: string;
};
const frameKey = browserResourceKey("browser.frame", "tab-b");
const frameKeyId = topicKeyId(frameKey);
type InputBody = Record<string, unknown> & {
  kind?: string;
  text?: string;
  viewer_id?: string;
};

const sleep = (ms: number) =>
  act(() => new Promise<void>((resolve) => setTimeout(resolve, ms)));

let sizes: {
  a: { width: number; height: number };
  b: { width: number; height: number };
};
let dpr: number;
let decoder: ReturnType<typeof mockFrameDecoder>;
const originalVisibility = Object.getOwnPropertyDescriptor(
  document,
  "visibilityState",
);
const originalInnerWidth = window.innerWidth;
const originalInnerHeight = window.innerHeight;

function sizeOf(element: Element) {
  const viewer = element.closest("[data-viewer]")?.getAttribute("data-viewer");
  return viewer === "b" ? sizes.b : sizes.a;
}

function setWindowSize(width: number, height: number) {
  Object.defineProperty(window, "innerWidth", {
    configurable: true,
    value: width,
  });
  Object.defineProperty(window, "innerHeight", {
    configurable: true,
    value: height,
  });
}

beforeEach(() => {
  decoder = mockFrameDecoder();
  sizes = { a: { width: 800, height: 400 }, b: { width: 600, height: 300 } };
  dpr = 1;
  setWindowSize(1024, 768);
  server.use(
    http.post("*/v1/browser/project/frame", () =>
      HttpResponse.json(
        { detail: "unexpected legacy polling" },
        { status: 500 },
      ),
    ),
  );
  Object.defineProperty(HTMLElement.prototype, "clientWidth", {
    configurable: true,
    get(this: HTMLElement) {
      return sizeOf(this).width;
    },
  });
  Object.defineProperty(HTMLElement.prototype, "clientHeight", {
    configurable: true,
    get(this: HTMLElement) {
      return sizeOf(this).height;
    },
  });
  Object.defineProperty(window, "devicePixelRatio", {
    configurable: true,
    get: () => dpr,
  });
});

afterEach(() => {
  Reflect.deleteProperty(HTMLElement.prototype, "clientWidth");
  Reflect.deleteProperty(HTMLElement.prototype, "clientHeight");
  Reflect.deleteProperty(window, "devicePixelRatio");
  setWindowSize(originalInnerWidth, originalInnerHeight);
  if (originalVisibility)
    Object.defineProperty(document, "visibilityState", originalVisibility);
  else Reflect.deleteProperty(document, "visibilityState");
  vi.restoreAllMocks();
});

/** An engine double that follows the pane-ownership contract between viewers. */
function paneEngine() {
  const bus = browserEventBus(liveStatus);
  let store: AppStore;
  let applied: Size | undefined;
  let owner: string | undefined;
  let clock = 0;
  let ownerEpoch = 0;
  let inputGate: Promise<void> | undefined;
  let toolOverride = false;
  const viewers = new Map<
    string,
    { seen: number; desired?: Size; interacted?: number }
  >();
  const resizes: ResizeBody[] = [];
  const inputs: InputBody[] = [];
  const releases: ReleaseBody[] = [];
  let resizeReply: (body: ResizeBody) => Response | undefined = () => undefined;
  let inputReply: (body: InputBody) => Response = (body) =>
    HttpResponse.json(
      {
        ok: true,
        runtime_id: body.runtime_id,
        tab_id: body.tab_id,
        input_delivery: "sent",
        input: health(inputs.length),
      },
      { status: 202 },
    );
  const see = (id: string) => {
    const known = viewers.get(id);
    if (known) return known;
    const viewer: { seen: number; desired?: Size; interacted?: number } = {
      seen: ++clock,
    };
    viewers.set(id, viewer);
    return viewer;
  };
  const elect = () => {
    let next: string | undefined;
    let best = -1;
    for (const [id, viewer] of viewers)
      if (viewer.interacted !== undefined && viewer.interacted > best) {
        best = viewer.interacted;
        next = id;
      }
    if (next === undefined)
      for (const [id, viewer] of viewers)
        if (viewer.seen > best) {
          best = viewer.seen;
          next = id;
        }
    if (next === owner) return;
    owner = next;
    ownerEpoch += 1;
    const desired = next ? viewers.get(next)?.desired : undefined;
    if (desired && !toolOverride) applied = desired;
  };
  const leave = (viewerId: string) => {
    viewers.delete(viewerId);
    elect();
  };
  server.use(
    http.post("*/v1/browser/project/resize", async ({ request }) => {
      const body = (await request.json()) as ResizeBody;
      resizes.push(body);
      const custom = resizeReply(body);
      if (custom) return custom;
      const size = {
        width: body.width,
        height: body.height,
        device_scale_factor: body.device_scale_factor,
      };
      if (body.viewer_id === undefined) {
        applied = size;
        return HttpResponse.json({ applied: true, reason: null });
      }
      const viewer = see(body.viewer_id);
      viewer.desired = size;
      if (body.claim) viewer.interacted = ++clock;
      elect();
      if (owner !== body.viewer_id)
        return HttpResponse.json({
          applied: false,
          reason: "pane_owned_by_another_viewer",
          owner_epoch: ownerEpoch,
        });
      if (toolOverride)
        return HttpResponse.json({
          applied: false,
          reason: "tool_viewport_override_active",
          owner_epoch: ownerEpoch,
        });
      applied = size;
      return HttpResponse.json({
        applied: true,
        reason: null,
        owner_epoch: ownerEpoch,
      });
    }),
    http.post("*/v1/browser/project/viewer/release", async ({ request }) => {
      const body = (await request.json()) as ReleaseBody;
      releases.push(body);
      leave(body.viewer_id);
      return new HttpResponse(null, { status: 204 });
    }),
    http.post("*/v1/browser/project/input", async ({ request }) => {
      const body = (await request.json()) as InputBody;
      inputs.push(body);
      if (inputGate) await inputGate;
      if (typeof body.viewer_id === "string") {
        see(body.viewer_id).interacted = ++clock;
        elect();
      }
      return inputReply(body);
    }),
  );
  return {
    bus,
    resizes,
    inputs,
    releases,
    render(ui = view()) {
      const rendered = render(ui);
      store = rendered.store;
      bus.start(store);
      return rendered;
    },
    resizeSettled: () =>
      waitFor(() =>
        expect(
          Object.values(store.getState()[browserApi.reducerPath].mutations)
            .filter(
              (mutation) => mutation?.endpointName === "projectBrowserResize",
            )
            .some((mutation) => mutation?.status === QueryStatus.pending),
        ).toBe(false),
      ),
    waitForFrameInterest: (expected = true) =>
      waitFor(() => expect(bus.has(frameKey)).toBe(expected)),
    frameControls: () =>
      bus.controls.flatMap((control) => {
        const keys = [...(control.replace ?? []), ...(control.reset ?? [])];
        return keys.some((key) => topicKeyId(key) === frameKeyId)
          ? [control]
          : [];
      }),
    publish: (overrides: Partial<ProjectBrowserFrame> = {}) => {
      const viewport = applied ?? {
        width: 800,
        height: 400,
        device_scale_factor: 1,
      };
      bus.frame(
        browserFrame({
          viewport,
          spatial_revision: `r-${viewport.width}x${viewport.height}@${viewport.device_scale_factor}`,
          mapping_id:
            overrides.spatial_input === false ? undefined : "pane-map",
          owner_viewer_id: owner,
          owner_epoch: ownerEpoch,
          ...overrides,
          ...(overrides.spatial_input === false
            ? { spatial_revision: "" }
            : {}),
        }),
      );
    },
    setStatus: bus.status,
    setToolOverride: (active: boolean) => {
      toolOverride = active;
      bus.status(withOverride(active));
    },
    grantTo: (viewerId: string, size: Size) => {
      const viewer = see(viewerId);
      viewer.desired = size;
      viewer.interacted = ++clock;
      elect();
    },
    leave,
    ownerEpoch: () => ownerEpoch,
    setResizeReply: (reply: (body: ResizeBody) => Response | undefined) => {
      resizeReply = reply;
    },
    setInputReply: (reply: (body: InputBody) => Response) => {
      inputReply = reply;
    },
    holdInputs: () => {
      let release: () => void = () => undefined;
      inputGate = new Promise<void>((resolve) => {
        release = resolve;
      });
      return () => {
        inputGate = undefined;
        release();
      };
    },
  };
}

const view = (viewer = "a") => (
  <div data-viewer={viewer}>
    <PaneSurfaceActivityProvider active>
      <ProjectBrowserTabSurface tabId="tab-b" />
    </PaneSurfaceActivityProvider>
  </div>
);
const sink = (root: HTMLElement = document.body) =>
  within(root).getByRole("textbox", { name: "Browser page input" });
const image = (root: HTMLElement = document.body) =>
  within(root).getByRole("img", { name: "Browser page" });
const placeImage = (img: HTMLElement) =>
  vi
    .spyOn(img, "getBoundingClientRect")
    .mockReturnValue(new DOMRect(0, 0, 800, 400));
const clickIn = (root: HTMLElement = document.body) => {
  const img = image(root);
  const bounds = placeImage(img);
  fireEvent.mouseDown(img, {
    clientX: 400,
    clientY: 200,
    button: 0,
    buttons: 1,
  });
  fireEvent.mouseUp(window, {
    clientX: 400,
    clientY: 200,
    button: 0,
    buttons: 0,
  });
  return bounds;
};
const pointerClick = (x: number, y: number): unknown[] => [
  expect.objectContaining({ phase: "down", x, y, button: "left" }),
  expect.objectContaining({ phase: "up", x, y, button: "left" }),
];
const sendText = (text: string, root: HTMLElement = document.body) =>
  fireEvent.input(sink(root), {
    target: { value: text },
    inputType: "insertText",
  });
const wheelOn = (
  target: HTMLElement,
  deltaY: number,
  { shiftKey = false, altKey = false, clientX = 400, clientY = 200 } = {},
) => {
  const event = new WheelEvent("wheel", {
    bubbles: true,
    cancelable: true,
    deltaY,
  });
  Object.defineProperty(event, "clientX", { value: clientX });
  Object.defineProperty(event, "clientY", { value: clientY });
  Object.defineProperty(event, "shiftKey", { value: shiftKey });
  Object.defineProperty(event, "altKey", { value: altKey });
  fireEvent(target, event);
  return event;
};
const pressKey = (key: string, root: HTMLElement = document.body) => {
  act(() => sink(root).focus());
  fireEvent.keyDown(sink(root), { key });
};
const expectFrameInterestUnchanged = (
  engine: ReturnType<typeof paneEngine>,
) => {
  expect(engine.bus.has(frameKey)).toBe(true);
  expect(engine.frameControls()).toHaveLength(1);
};

async function liveView(engine = paneEngine()) {
  const rendered = engine.render();
  await engine.waitForFrameInterest();
  engine.publish();
  const first = await screen.findByRole("img", { name: "Browser page" });
  await waitFor(() => expect(sink()).toBeEnabled());
  return { engine, first, ...rendered };
}

describe("Project browser pane: geometry recovery", () => {
  it("re-asserts its pane once on a foreign spatial viewport and then follows a tool override", async () => {
    const { engine } = await liveView();
    engine.setResizeReply(() =>
      HttpResponse.json({
        applied: false,
        reason: "tool_viewport_override_active",
      }),
    );
    engine.publish({ viewport: TOOL, spatial_revision: "tool-1" });
    await waitFor(() => expect(engine.resizes).toHaveLength(2));
    expect(engine.resizes[1]).toMatchObject({
      width: 800,
      height: 400,
      device_scale_factor: 1,
    });
    expect(await screen.findByText(TOOL_VIEWPORT)).toBeInTheDocument();
    const before = image();
    engine.publish({ viewport: TOOL, spatial_revision: "tool-2" });
    await waitFor(() => expect(image()).not.toBe(before));
    await waitFor(() => expect(sink()).toBeEnabled());
    expect(screen.queryByText(WAITING)).not.toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    clickIn();
    await waitFor(() => expect(engine.inputs).toHaveLength(1));
    expect(engine.inputs[0]).toMatchObject({
      kind: "pointer",
      spatial_revision: "tool-2",
      events: pointerClick(640, 360),
    });
    expect(engine.resizes).toHaveLength(2);
    expectFrameInterestUnchanged(engine);
  });

  it("keeps a live display-only picture when a foreign size persists, without a resize war", async () => {
    const { engine, first } = await liveView();
    const other = { width: 600, height: 300, device_scale_factor: 1 };
    for (let i = 0; i < 10; i++) {
      engine.publish({ viewport: other, spatial_revision: `other-${i}` });
      await sleep(100);
    }
    await waitFor(() => expect(image()).not.toBe(first));
    expect(engine.resizes).toHaveLength(2);
    expectFrameInterestUnchanged(engine);
    expect(screen.getByText(FOREIGN)).toBeInTheDocument();
    expect(screen.queryByText(WAITING)).not.toBeInTheDocument();
    expect(sink()).toBeEnabled();
    expect(clickIn()).not.toHaveBeenCalled();
    fireEvent.keyDown(sink(), { key: "Enter" });
    await waitFor(() =>
      expect(engine.inputs).toEqual([
        expect.objectContaining({ kind: "key", key: "Enter" }),
      ]),
    );
  });

  it("re-measures when devicePixelRatio changes without a layout change", async () => {
    const listeners = new Set<() => void>();
    const original = window.matchMedia.bind(window);
    vi.spyOn(window, "matchMedia").mockImplementation((media: string) => {
      if (!media.includes("resolution")) return original(media);
      return {
        media,
        matches: true,
        onchange: null,
        addEventListener: (_type: string, listener: () => void) =>
          listeners.add(listener),
        removeEventListener: (_type: string, listener: () => void) =>
          listeners.delete(listener),
        addListener: vi.fn(),
        removeListener: vi.fn(),
        dispatchEvent: () => true,
      } as unknown as MediaQueryList;
    });
    const engine = paneEngine();
    engine.render();
    await waitFor(() => expect(engine.resizes).toHaveLength(1));
    expect(engine.resizes[0].device_scale_factor).toBe(1);
    dpr = 1.8;
    await sleep(200);
    expect(engine.resizes).toHaveLength(1);
    act(() => {
      for (const listener of [...listeners]) listener();
    });
    await waitFor(() => expect(engine.resizes).toHaveLength(2));
    expect(engine.resizes[1]).toMatchObject({
      width: 800,
      height: 400,
      device_scale_factor: 1.8,
    });
  });

  it("measures a slot that never contains the frame, so an unstyled frame cannot grow the pane", async () => {
    let observed: Element | undefined;
    let notify: (width: number, height: number) => void = () => {
      throw new Error("not observing");
    };
    vi.spyOn(globalThis, "ResizeObserver").mockImplementation((callback) => {
      const instance = {
        observe: vi.fn((element: Element) => {
          observed = element;
        }),
        disconnect: vi.fn(),
        unobserve: vi.fn(),
      } as unknown as ResizeObserver;
      notify = (width, height) =>
        callback(
          [{ contentRect: { width, height } } as ResizeObserverEntry],
          instance,
        );
      return instance;
    });
    dpr = 1.8;
    sizes.a = { width: 649, height: 499 };
    let natural = { width: 600, height: 300 };
    vi.spyOn(
      HTMLImageElement.prototype,
      "naturalWidth",
      "get",
    ).mockImplementation(() => natural.width);
    vi.spyOn(
      HTMLImageElement.prototype,
      "naturalHeight",
      "get",
    ).mockImplementation(() => natural.height);
    const engine = paneEngine();
    engine.render();
    for (let i = 0; i < 4; i++) {
      await engine.waitForFrameInterest();
      const pane = engine.resizes[engine.resizes.length - 1];
      const longest =
        Math.max(pane.width, pane.height) * pane.device_scale_factor;
      const scale = Math.min(1, Math.min(2560, Math.ceil(longest)) / longest);
      natural = {
        width: Math.round(pane.width * pane.device_scale_factor * scale),
        height: Math.round(pane.height * pane.device_scale_factor * scale),
      };
      engine.publish({
        width: natural.width,
        height: natural.height,
        spatial_revision: `loop-${i}`,
      });
      await waitFor(() => expect(decoder.decode).toHaveBeenCalledTimes(i + 1));
      await waitFor(() => expect(sink()).toBeEnabled());
      const unstyledHeight = observed?.contains(image())
        ? natural.height + 55
        : 499;
      act(() => notify(649, unstyledHeight));
    }
    expect(observed).toBeDefined();
    expect(observed?.contains(image())).toBe(false);
    expect(engine.resizes.map((resize) => resize.height)).toEqual([499]);
    expectFrameInterestUnchanged(engine);
  });

  it("requests an aspect-clamped pane for an extreme slot and never more than the window", async () => {
    setWindowSize(3000, 3000);
    sizes.a = { width: 287, height: 2615 };
    const tall = paneEngine();
    const first = tall.render();
    await waitFor(() => expect(tall.resizes).toHaveLength(1));
    expect(tall.resizes[0]).toMatchObject({ width: 287, height: 1722 });
    first.unmount();

    setWindowSize(1024, 768);
    sizes.a = { width: 2000, height: 1500 };
    const wide = paneEngine();
    wide.render();
    await waitFor(() => expect(wide.resizes).toHaveLength(1));
    expect(wide.resizes[0]).toMatchObject({ width: 1024, height: 768 });
  });
});

describe("Project browser pane: busy, stale and hidden causes", () => {
  it.each([
    [
      "a tab_busy code",
      { detail: "this tab is busy with a browser tool", code: "tab_busy" },
      TAB_BUSY,
    ],
    [
      "no code",
      { detail: "the project browser is busy with another operation" },
      RUNTIME_BUSY,
    ],
  ] as const)(
    "keeps frame interest while a resize is refused with %s and names the cause",
    async (_label, refusal, notice) => {
      const { engine } = await liveView();
      const attempts: number[] = [];
      engine.setResizeReply(() => {
        attempts.push(performance.now());
        return HttpResponse.json(refusal, { status: 409 });
      });
      sizes.a = { width: 700, height: 400 };
      fireEvent(window, new Event("resize"));
      expect(await screen.findByText(notice)).toBeInTheDocument();
      const shown = image();
      engine.publish({ title: "still live" });
      await waitFor(() => expect(image()).not.toBe(shown));
      await waitFor(() => expect(attempts.length).toBeGreaterThanOrEqual(3), {
        timeout: 4000,
      });
      expect(screen.getByText(notice)).toBeInTheDocument();
      expect(screen.queryByText(WAITING)).not.toBeInTheDocument();
      expect(screen.queryByRole("alert")).not.toBeInTheDocument();
      expectFrameInterestUnchanged(engine);
    },
  );

  it("keeps input enabled and queued input alive when browser status reports busy", async () => {
    const { engine, store } = await liveView();
    const release = engine.holdInputs();
    sendText("in flight");
    await waitFor(() => expect(engine.inputs).toHaveLength(1));
    sendText("queued");
    engine.setStatus({ ...liveStatus, busy: true, tabs: [] });
    await waitFor(() =>
      expect(selectProjectBrowserStatus(store.getState())?.busy).toBe(true),
    );
    expect(sink()).toBeEnabled();
    expect(screen.queryByText(WAITING)).not.toBeInTheDocument();
    release();
    await waitFor(() =>
      expect(engine.inputs.map((input) => input.text)).toEqual([
        "in flight",
        "queued",
      ]),
    );
    expectFrameInterestUnchanged(engine);
  });

  it("forwards stale clicks and wheels once without the expired revision, before later input", async () => {
    const { engine, first } = await liveView();
    engine.setInputReply((body) =>
      body.spatial_revision
        ? HttpResponse.json(
            { detail: STALE, code: "stale_frame" },
            { status: 409 },
          )
        : HttpResponse.json({ ok: true }),
    );
    clickIn();
    wheelOn(first, 80, { shiftKey: true });
    sendText("after");
    await waitFor(() => expect(engine.inputs.at(-1)?.text).toBe("after"));
    expect(engine.inputs).toHaveLength(4);
    const [refused, ...delivered] = engine.inputs;
    expect(refused.spatial_revision).toBeTruthy();
    expect(delivered).toMatchObject([
      { kind: "pointer", events: pointerClick(400, 200) },
      { kind: "wheel", x: 400, y: 200, dy: 80, modifiers: ["Shift"] },
      { kind: "text", text: "after" },
    ]);
    for (const request of delivered)
      expect(request).not.toHaveProperty("spatial_revision");
    expect(refused).not.toHaveProperty("mapping_id");
    expect(delivered[0]).toEqual({
      ...refused,
      spatial_revision: undefined,
      mapping_id: "pane-map",
    });
    expect(delivered[1]).toHaveProperty("mapping_id", "pane-map");
    expect(delivered[2]).not.toHaveProperty("mapping_id");
    for (const request of engine.inputs)
      expect(request).toMatchObject({
        runtime_id: "runtime-a",
        tab_id: "tab-b",
        viewer_id: engine.resizes[0].viewer_id,
      });
    expect(screen.queryByText(STALE_HINT)).not.toBeInTheDocument();
    expect(screen.queryByText(WAITING)).not.toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expectFrameInterestUnchanged(engine);
    expect(sink()).toBeEnabled();
  });

  it("reports an ambiguous error on the unrevisioned request even after another paint", async () => {
    const { engine, first } = await liveView();
    let release: () => void = () => {
      throw new Error("retry was not held");
    };
    engine.setInputReply((body) => {
      if (body.spatial_revision) {
        release = engine.holdInputs();
        return HttpResponse.json(
          { code: "stale_frame", detail: STALE },
          { status: 409 },
        );
      }
      return HttpResponse.json({ detail: STALE }, { status: 409 });
    });
    clickIn();
    await waitFor(() => expect(engine.inputs).toHaveLength(2));
    expect(engine.inputs[1]).not.toHaveProperty("spatial_revision");
    engine.publish({ spatial_revision: "next" });
    await waitFor(() => expect(image()).not.toBe(first));
    release();
    expect(await screen.findByRole("alert")).toHaveTextContent(STALE);
    expect(engine.inputs).toHaveLength(2);
  });

  it("matches the stale-frame refusal on its code, never on the message text", async () => {
    const { engine } = await liveView();
    engine.setInputReply(() =>
      HttpResponse.json({ detail: STALE }, { status: 409 }),
    );
    clickIn();
    expect(await screen.findByRole("alert")).toHaveTextContent(STALE);
    expectFrameInterestUnchanged(engine);
    expect(screen.queryByText(STALE_HINT)).not.toBeInTheDocument();
  });

  it("names the hidden window but never asks for a fresh frame on resume", async () => {
    const { engine, first } = await liveView();
    Object.defineProperty(document, "visibilityState", {
      configurable: true,
      value: "hidden",
    });
    fireEvent(document, new Event("visibilitychange"));
    await engine.waitForFrameInterest(false);
    expect(screen.getByText(HIDDEN)).toBeInTheDocument();
    expect(screen.queryByText(WAITING)).not.toBeInTheDocument();
    Object.defineProperty(document, "visibilityState", {
      configurable: true,
      value: "visible",
    });
    fireEvent(document, new Event("visibilitychange"));
    await engine.waitForFrameInterest();
    expect(screen.queryByText(WAITING)).not.toBeInTheDocument();
    expect(screen.queryByText(HIDDEN)).not.toBeInTheDocument();
    engine.publish();
    await waitFor(() => expect(image()).not.toBe(first));
    expect(screen.queryByText(WAITING)).not.toBeInTheDocument();
    expect(sink()).toBeEnabled();
  });

  it("shows the agent viewport notice from the tab status and follows the tool viewport without re-asserting", async () => {
    const engine = paneEngine();
    engine.setStatus(withOverride(true));
    engine.setResizeReply(() =>
      HttpResponse.json({
        applied: false,
        reason: "tool_viewport_override_active",
      }),
    );
    engine.render();
    await engine.waitForFrameInterest();
    engine.publish({ viewport: TOOL, spatial_revision: "tool" });
    expect(await screen.findByText(TOOL_VIEWPORT)).toBeInTheDocument();
    await waitFor(() => expect(sink()).toBeEnabled());
    clickIn();
    await waitFor(() =>
      expect(engine.inputs).toEqual([
        expect.objectContaining({
          kind: "pointer",
          events: pointerClick(640, 360),
        }),
      ]),
    );
    expect(engine.resizes).toHaveLength(1);
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    engine.setStatus(withOverride(false));
    await waitFor(() =>
      expect(screen.queryByText(TOOL_VIEWPORT)).not.toBeInTheDocument(),
    );
  });
});

describe("Project browser pane: pending and navigation causes", () => {
  it("keeps frame interest and names the cause while a new pane size is pending", async () => {
    const { engine } = await liveView();
    let releaseResize: () => void = () => undefined;
    const held = new Promise<void>((resolve) => {
      releaseResize = resolve;
    });
    engine.setResizeReply(() => undefined);
    server.use(
      http.post("*/v1/browser/project/resize", async ({ request }) => {
        engine.resizes.push((await request.json()) as ResizeBody);
        await held;
        return HttpResponse.json({ applied: true, reason: null });
      }),
    );
    sizes.a = { width: 700, height: 400 };
    fireEvent(window, new Event("resize"));
    expect(
      await screen.findByText("Resizing the browser pane…"),
    ).toBeInTheDocument();
    expect(sink()).toBeDisabled();
    const shown = image();
    engine.publish({ title: "still live" });
    await waitFor(() => expect(image()).not.toBe(shown));
    expectFrameInterestUnchanged(engine);
    releaseResize();
    await engine.resizeSettled();
    expect(engine.resizes[1]).toMatchObject({
      width: 700,
      height: 400,
      device_scale_factor: 1,
    });
    expectFrameInterestUnchanged(engine);
    engine.publish({
      viewport: { width: 700, height: 400, device_scale_factor: 1 },
    });
    await waitFor(() => expect(sink()).toBeEnabled());
    expect(
      screen.queryByText("Resizing the browser pane…"),
    ).not.toBeInTheDocument();
  });

  it("names a toolbar navigation as the cause while it is in flight", async () => {
    await liveView();
    let releaseNavigation: () => void = () => undefined;
    const held = new Promise<void>((resolve) => {
      releaseNavigation = resolve;
    });
    server.use(
      http.post("*/v1/browser/project/navigate", async () => {
        await held;
        return HttpResponse.json(liveStatus);
      }),
    );
    fireEvent.click(screen.getByRole("button", { name: "Reload" }));
    expect(await screen.findByText("Loading the page…")).toBeInTheDocument();
    expect(sink()).toBeDisabled();
    releaseNavigation();
    await waitFor(() =>
      expect(screen.queryByText("Loading the page…")).not.toBeInTheDocument(),
    );
  });
});

describe("Project browser pane: several viewers", () => {
  it("gives the pane to one viewer, keeps the other display-only and lets a gesture claim it without a resize war", async () => {
    const engine = paneEngine();
    const a = engine.render(view("a"));
    await engine.waitForFrameInterest();
    engine.publish();
    await within(a.container).findByRole("img", { name: "Browser page" });
    await waitFor(() => expect(sink(a.container)).toBeEnabled());

    const b = render(view("b"), { store: a.store });
    await waitFor(() => expect(engine.resizes).toHaveLength(2));
    await engine.resizeSettled();
    expectFrameInterestUnchanged(engine);
    for (let i = 0; i < 12; i++) {
      engine.publish();
      await sleep(250);
    }
    const viewerA = engine.resizes[0].viewer_id;
    const viewerB = engine.resizes[1].viewer_id;
    expect(viewerA).toMatch(/^[A-Za-z0-9_-]{1,64}$/);
    expect(viewerB).toMatch(/^[A-Za-z0-9_-]{1,64}$/);
    expect(viewerA).not.toBe(viewerB);
    expect(engine.resizes).toMatchObject([
      { tab_id: "tab-b", width: 800, height: 400 },
      { tab_id: "tab-b", width: 600, height: 300 },
    ]);
    expect(within(a.container).getByText(OTHER_VIEW)).toBeInTheDocument();
    expect(within(b.container).queryByText(OTHER_VIEW)).toBeNull();
    expect(sink(b.container)).toBeEnabled();
    expect(within(a.container).queryByText(WAITING)).toBeNull();

    const shownInA = image(a.container);
    const bounds = placeImage(shownInA);
    fireEvent.pointerDown(shownInA, { clientX: 400, clientY: 200 });
    fireEvent.mouseDown(shownInA, {
      clientX: 400,
      clientY: 200,
      button: 0,
      buttons: 1,
    });
    fireEvent.mouseUp(window, {
      clientX: 400,
      clientY: 200,
      button: 0,
      buttons: 0,
    });
    await waitFor(() => expect(engine.resizes).toHaveLength(3));
    expect(engine.resizes[2]).toMatchObject({
      viewer_id: viewerA,
      claim: true,
      width: 800,
      height: 400,
    });
    expect(bounds).not.toHaveBeenCalled();
    for (let i = 0; i < 4; i++) {
      engine.publish();
      await sleep(100);
    }
    await waitFor(() =>
      expect(within(a.container).queryByText(OTHER_VIEW)).toBeNull(),
    );
    expect(within(b.container).getByText(OTHER_VIEW)).toBeInTheDocument();
    await waitFor(() => expect(sink(a.container)).toBeEnabled());
    clickIn(a.container);
    await waitFor(() => expect(engine.inputs).toHaveLength(1));
    expect(engine.inputs[0]).toMatchObject({
      kind: "pointer",
      viewer_id: viewerA,
      events: pointerClick(400, 200),
    });

    act(() => sink(b.container).focus());
    fireEvent.keyDown(sink(b.container), { key: "Enter" });
    sendText("not forwarded", b.container);
    await waitFor(() => expect(engine.resizes).toHaveLength(4));
    expect(engine.resizes[3]).toMatchObject({
      viewer_id: viewerB,
      claim: true,
      width: 600,
      height: 300,
    });
    await sleep(300);
    expect(engine.inputs).toHaveLength(1);
    expect(engine.resizes).toHaveLength(4);

    for (let i = 0; i < 3; i++) {
      engine.publish();
      await sleep(100);
    }
    await waitFor(() =>
      expect(within(a.container).getByText(OTHER_VIEW)).toBeInTheDocument(),
    );
    const wheelInA = image(a.container);
    placeImage(wheelInA);
    const wheel = new WheelEvent("wheel", {
      bubbles: true,
      cancelable: true,
      deltaY: 120,
    });
    Object.defineProperty(wheel, "clientX", { value: 400 });
    Object.defineProperty(wheel, "clientY", { value: 200 });
    fireEvent(wheelInA, wheel);
    expect(wheel.defaultPrevented).toBe(true);
    await waitFor(() => expect(engine.resizes).toHaveLength(5));
    expect(engine.resizes[4]).toMatchObject({
      viewer_id: viewerA,
      claim: true,
    });
    await sleep(300);
    expect(engine.inputs).toHaveLength(1);

    engine.publish();
    expect(
      await within(b.container).findByText(OTHER_VIEW),
    ).toBeInTheDocument();
    const oldEpoch = engine.ownerEpoch();
    a.unmount();
    await waitFor(() =>
      expect(engine.releases).toEqual([
        { runtime_id: "runtime-a", tab_id: "tab-b", viewer_id: viewerA },
      ]),
    );
    expect(engine.ownerEpoch()).toBeGreaterThan(oldEpoch);
    expectFrameInterestUnchanged(engine);
    engine.publish();
    await waitFor(() =>
      expect(within(b.container).queryByText(OTHER_VIEW)).toBeNull(),
    );
    clickIn(b.container);
    await waitFor(() =>
      expect(engine.inputs[1]).toMatchObject({
        kind: "pointer",
        viewer_id: viewerB,
        events: pointerClick(300, 150),
      }),
    );
    expect(engine.resizes).toHaveLength(5);
  }, 20_000);
});

describe("Project browser pane: ownership handoff", () => {
  async function nonOwnerView(engine = paneEngine()) {
    engine.grantTo("other-view", OLD_OWNER);
    const rendered = engine.render();
    await engine.waitForFrameInterest();
    engine.publish();
    expect(await screen.findByText(OTHER_VIEW)).toBeInTheDocument();
    return { engine, ...rendered };
  }
  const claims = (engine: ReturnType<typeof paneEngine>) =>
    engine.resizes.filter((resize) => resize.claim === true);
  const publishAndPaint = async (
    engine: ReturnType<typeof paneEngine>,
    overrides: Partial<ProjectBrowserFrame>,
  ) => {
    const before = image();
    engine.publish(overrides);
    await waitFor(() => expect(image()).not.toBe(before));
  };
  const claimSettled = async (
    engine: ReturnType<typeof paneEngine>,
    count: number,
  ) => {
    await waitFor(() => expect(claims(engine)).toHaveLength(count));
    await engine.resizeSettled();
    await engine.waitForFrameInterest();
  };

  it("consumes the whole gesture that claimed the pane, even when ownership arrives before the release", async () => {
    const { engine } = await nonOwnerView();
    const shown = image();
    placeImage(shown);
    fireEvent.pointerDown(shown, { clientX: 400, clientY: 200 });
    fireEvent.mouseDown(shown, {
      clientX: 400,
      clientY: 200,
      button: 0,
      buttons: 1,
    });
    await claimSettled(engine, 1);
    await publishAndPaint(engine, {});
    await waitFor(() =>
      expect(screen.queryByText(OTHER_VIEW)).not.toBeInTheDocument(),
    );
    expect(screen.queryByText(TAKING)).not.toBeInTheDocument();
    const owned = image();
    placeImage(owned);
    fireEvent.pointerUp(owned, { clientX: 400, clientY: 200 });
    fireEvent.mouseUp(window, {
      clientX: 400,
      clientY: 200,
      button: 0,
      buttons: 0,
    });
    await sleep(200);
    expect(engine.inputs).toEqual([]);
    fireEvent.pointerDown(owned, { clientX: 400, clientY: 200 });
    clickIn();
    await waitFor(() => expect(engine.inputs).toHaveLength(1));
    expect(engine.inputs[0]).toMatchObject({
      kind: "pointer",
      events: pointerClick(400, 200),
    });
  });

  it("drops queued key and text input when a frame reports that another view owns the pane", async () => {
    const { engine } = await liveView();
    const release = engine.holdInputs();
    sendText("held");
    await waitFor(() => expect(engine.inputs).toHaveLength(1));
    fireEvent.keyDown(sink(), { key: "Enter" });
    sendText("queued");
    engine.grantTo("other-view", OLD_OWNER);
    engine.publish();
    expect(await screen.findByText(OTHER_VIEW)).toBeInTheDocument();
    release();
    await sleep(300);
    expect(engine.inputs.map((input) => input.text ?? input.kind)).toEqual([
      "held",
    ]);
  });

  it("becomes display-only as soon as a resize answer says another view owns the pane", async () => {
    const { engine } = await liveView();
    engine.setResizeReply(() =>
      HttpResponse.json({
        applied: false,
        reason: "pane_owned_by_another_viewer",
      }),
    );
    sizes.a = { width: 800, height: 500 };
    fireEvent(window, new Event("resize"));
    await waitFor(() => expect(engine.resizes).toHaveLength(2));
    expect(await screen.findByText(OTHER_VIEW)).toBeInTheDocument();
    expectFrameInterestUnchanged(engine);
    expect(clickIn()).not.toHaveBeenCalled();
    pressKey("Enter");
    await waitFor(() => expect(engine.resizes).toHaveLength(3));
    expect(engine.resizes[2]).toMatchObject({
      claim: true,
      width: 800,
      height: 500,
    });
    await sleep(200);
    expect(engine.inputs).toEqual([]);
  });

  it("keeps input blocked after a claim until a frame matches the claimed pane", async () => {
    const { engine } = await nonOwnerView();
    pressKey("Enter");
    await claimSettled(engine, 1);
    expect(engine.inputs).toEqual([]);
    await publishAndPaint(engine, {
      spatial_input: false,
      viewport: OLD_OWNER,
      spatial_revision: "old-display",
    });
    expect(screen.getByText(TAKING)).toBeInTheDocument();
    pressKey("Enter");
    sendText("blocked");
    await publishAndPaint(engine, {
      viewport: OLD_OWNER,
      spatial_revision: "old-interactive",
    });
    expect(screen.getByText(TAKING)).toBeInTheDocument();
    pressKey("Enter");
    expect(clickIn()).not.toHaveBeenCalled();
    await sleep(200);
    expect(engine.inputs).toEqual([]);
    await publishAndPaint(engine, {
      spatial_revision: "claimed",
    });
    await waitFor(() =>
      expect(screen.queryByText(TAKING)).not.toBeInTheDocument(),
    );
    pressKey("Enter");
    await waitFor(() =>
      expect(engine.inputs).toEqual([
        expect.objectContaining({ kind: "key", key: "Enter" }),
      ]),
    );
  });

  it("does not accept this view's previous pane size as the claimed pane", async () => {
    const { engine } = await liveView();
    sizes.a = { width: 700, height: 400 };
    fireEvent(window, new Event("resize"));
    await engine.waitForFrameInterest();
    await waitFor(() => expect(engine.resizes).toHaveLength(2));
    await engine.resizeSettled();
    engine.grantTo("other-view", OLD_OWNER);
    await publishAndPaint(engine, {});
    expect(screen.getByText(OTHER_VIEW)).toBeInTheDocument();
    pressKey("Enter");
    await claimSettled(engine, 1);
    expect(claims(engine)[0]).toMatchObject({ width: 700, height: 400 });
    await publishAndPaint(engine, {
      viewport: { width: 800, height: 400, device_scale_factor: 1 },
      spatial_revision: "previous-size",
    });
    expect(screen.getByText(TAKING)).toBeInTheDocument();
    pressKey("Enter");
    expect(clickIn()).not.toHaveBeenCalled();
    await sleep(200);
    expect(engine.inputs).toEqual([]);
    await publishAndPaint(engine, {
      spatial_revision: "claimed",
    });
    await waitFor(() =>
      expect(screen.queryByText(TAKING)).not.toBeInTheDocument(),
    );
    pressKey("Enter");
    await waitFor(() => expect(engine.inputs).toHaveLength(1));
  });

  it("accepts the agent's viewport after a claim only from an interactive frame of the new owner", async () => {
    const engine = paneEngine();
    engine.setToolOverride(true);
    await nonOwnerView(engine);
    pressKey("Enter");
    await claimSettled(engine, 1);
    await publishAndPaint(engine, {
      spatial_input: false,
      viewport: TOOL,
      spatial_revision: "tool-display",
    });
    expect(screen.getByText(TAKING)).toBeInTheDocument();
    pressKey("Enter");
    await sleep(200);
    expect(engine.inputs).toEqual([]);
    await publishAndPaint(engine, {
      viewport: TOOL,
      spatial_revision: "tool-interactive",
    });
    await waitFor(() =>
      expect(screen.queryByText(TAKING)).not.toBeInTheDocument(),
    );
    clickIn();
    await waitFor(() =>
      expect(engine.inputs).toEqual([
        expect.objectContaining({
          kind: "pointer",
          events: pointerClick(640, 360),
        }),
      ]),
    );
  });

  it("keeps the agent viewport notice when another view owns the pane", async () => {
    const engine = paneEngine();
    engine.setToolOverride(true);
    engine.grantTo("other-view", OLD_OWNER);
    engine.render();
    expect(await screen.findByText(TOOL_VIEWPORT)).toBeInTheDocument();
    await waitFor(() => expect(engine.resizes).toHaveLength(1));
    await engine.waitForFrameInterest();
    await sleep(100);
    expect(screen.getByText(TOOL_VIEWPORT)).toBeInTheDocument();
    engine.publish();
    expect(await screen.findByText(OTHER_VIEW)).toBeInTheDocument();
    expect(screen.getByText(TOOL_VIEWPORT)).toBeInTheDocument();
  });

  it("promotes a claim only after a matching owner frame is received, decoded and presented", async () => {
    const { engine } = await liveView();
    engine.setResizeReply((body) =>
      body.claim
        ? undefined
        : HttpResponse.json({
            applied: false,
            reason: "pane_owned_by_another_viewer",
          }),
    );
    sizes.a = { width: 800, height: 500 };
    fireEvent(window, new Event("resize"));
    expect(await screen.findByText(OTHER_VIEW)).toBeInTheDocument();
    pressKey("Enter");
    await claimSettled(engine, 1);
    expect(claims(engine)[0]).toMatchObject({ width: 800, height: 500 });

    pressKey("Enter");
    sendText("before a frame arrives");
    await sleep(200);
    expect(engine.inputs).toEqual([]);
    expect(screen.getByText(TAKING)).toBeInTheDocument();

    let finishDecode: () => void = () => undefined;
    decoder.decode.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          finishDecode = resolve;
        }),
    );
    const decodes = decoder.decode.mock.calls.length;
    engine.publish({ spatial_revision: "claimed" });
    await waitFor(() =>
      expect(decoder.decode).toHaveBeenCalledTimes(decodes + 1),
    );
    pressKey("Enter");
    sendText("decoding");
    await sleep(200);
    expect(engine.inputs).toEqual([]);
    expect(screen.getByText(TAKING)).toBeInTheDocument();

    const displayed = image();
    act(() => finishDecode());
    await waitFor(() => expect(image()).not.toBe(displayed));
    await waitFor(() =>
      expect(screen.queryByText(TAKING)).not.toBeInTheDocument(),
    );
    pressKey("Enter");
    await waitFor(() =>
      expect(engine.inputs).toEqual([
        expect.objectContaining({ kind: "key", key: "Enter" }),
      ]),
    );
  });

  it("cancels a pending promotion when a resize sent after the claim is answered by another owner", async () => {
    sizes.a = { width: 600, height: 373 };
    const { engine } = await liveView();
    engine.setResizeReply((body) =>
      body.claim
        ? undefined
        : HttpResponse.json({
            applied: false,
            reason: "pane_owned_by_another_viewer",
          }),
    );
    sizes.a = { width: 600, height: 413 };
    fireEvent(window, new Event("resize"));
    expect(await screen.findByText(OTHER_VIEW)).toBeInTheDocument();
    pressKey("Enter");
    await claimSettled(engine, 1);
    expect(claims(engine)[0]).toMatchObject({ width: 600, height: 413 });

    let finishDecode: () => void = () => undefined;
    decoder.decode.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          finishDecode = resolve;
        }),
    );
    const decodes = decoder.decode.mock.calls.length;
    engine.publish({ spatial_revision: "claimed" });
    await waitFor(() =>
      expect(decoder.decode).toHaveBeenCalledTimes(decodes + 1),
    );

    const resizesBefore = engine.resizes.length;
    sizes.a = { width: 600, height: 433 };
    fireEvent(window, new Event("resize"));
    await waitFor(() => expect(engine.resizes).toHaveLength(resizesBefore + 1));
    expect(engine.resizes[resizesBefore]).toMatchObject({
      width: 600,
      height: 433,
    });
    expect(engine.resizes[resizesBefore].claim).toBeUndefined();
    await sleep(150);
    expectFrameInterestUnchanged(engine);

    const displayed = image();
    act(() => finishDecode());
    await waitFor(() => expect(image()).not.toBe(displayed));
    await sleep(150);
    expect(screen.getByText(OTHER_VIEW)).toBeInTheDocument();
    pressKey("Enter");
    sendText("after the denial");
    await sleep(200);
    expect(engine.inputs).toEqual([]);
    await waitFor(() => expect(claims(engine)).toHaveLength(2));
    expect(await screen.findByText(TAKING)).toBeInTheDocument();
  });

  it("drops a pending promotion when a superseded resize is answered by another owner", async () => {
    sizes.a = { width: 600, height: 373 };
    const { engine } = await liveView();
    engine.setResizeReply((body) =>
      body.claim
        ? undefined
        : HttpResponse.json({
            applied: false,
            reason: "pane_owned_by_another_viewer",
          }),
    );
    sizes.a = { width: 600, height: 413 };
    fireEvent(window, new Event("resize"));
    expect(await screen.findByText(OTHER_VIEW)).toBeInTheDocument();
    pressKey("Enter");
    await claimSettled(engine, 1);
    expect(claims(engine)[0]).toMatchObject({ width: 600, height: 413 });

    let finishDecode: () => void = () => undefined;
    decoder.decode.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          finishDecode = resolve;
        }),
    );
    const decodes = decoder.decode.mock.calls.length;
    engine.publish({ spatial_revision: "claimed" });
    await waitFor(() =>
      expect(decoder.decode).toHaveBeenCalledTimes(decodes + 1),
    );

    let releaseDenial: () => void = () => undefined;
    const denial = new Promise<void>((resolve) => {
      releaseDenial = resolve;
    });
    server.use(
      http.post("*/v1/browser/project/resize", async ({ request }) => {
        const body = (await request.json()) as ResizeBody;
        engine.resizes.push(body);
        if (body.height === 433) {
          await denial;
          return HttpResponse.json({
            applied: false,
            reason: "pane_owned_by_another_viewer",
          });
        }
        return HttpResponse.json({ applied: true, reason: null });
      }),
    );
    const resizesBefore = engine.resizes.length;
    try {
      sizes.a = { width: 600, height: 433 };
      fireEvent(window, new Event("resize"));
      await waitFor(() =>
        expect(engine.resizes).toHaveLength(resizesBefore + 1),
      );
      expect(engine.resizes[resizesBefore]).toMatchObject({ height: 433 });
      expect(engine.resizes[resizesBefore].claim).toBeUndefined();
      sizes.a = { width: 600, height: 453 };
      fireEvent(window, new Event("resize"));
      await sleep(50);
      expect(engine.resizes).toHaveLength(resizesBefore + 1);
    } finally {
      releaseDenial();
    }
    await waitFor(() => expect(engine.resizes).toHaveLength(resizesBefore + 2));
    expect(engine.resizes[resizesBefore + 1]).toMatchObject({ height: 453 });
    expect(engine.resizes[resizesBefore + 1].claim).toBeUndefined();
    await sleep(150);
    expectFrameInterestUnchanged(engine);

    const displayed = image();
    act(() => finishDecode());
    await waitFor(() => expect(image()).not.toBe(displayed));
    await sleep(150);
    expect(screen.getByText(OTHER_VIEW)).toBeInTheDocument();
    pressKey("Enter");
    sendText("after the denial");
    await sleep(200);
    expect(engine.inputs).toEqual([]);
    await waitFor(() => expect(claims(engine)).toHaveLength(2));
    expect(claims(engine)[1]).toMatchObject({ height: 453 });
  });

  it("returns to display-only without claiming again when a superseded claim is answered by another owner", async () => {
    const { engine } = await nonOwnerView();
    let releaseClaim: () => void = () => undefined;
    const held = new Promise<void>((resolve) => {
      releaseClaim = resolve;
    });
    server.use(
      http.post("*/v1/browser/project/resize", async ({ request }) => {
        const body = (await request.json()) as ResizeBody;
        engine.resizes.push(body);
        if (body.claim && body.height === 400) await held;
        return HttpResponse.json({
          applied: false,
          reason: "pane_owned_by_another_viewer",
        });
      }),
    );
    const resizesBefore = engine.resizes.length;
    try {
      pressKey("Enter");
      await waitFor(() => expect(claims(engine)).toHaveLength(1));
      expect(await screen.findByText(TAKING)).toBeInTheDocument();
      sizes.a = { width: 800, height: 420 };
      fireEvent(window, new Event("resize"));
      await sleep(50);
    } finally {
      releaseClaim();
    }
    await waitFor(() => expect(engine.resizes).toHaveLength(resizesBefore + 2));
    expect(engine.resizes[resizesBefore + 1]).toMatchObject({ height: 420 });
    expect(engine.resizes[resizesBefore + 1].claim).toBeUndefined();
    await sleep(150);
    expect(claims(engine)).toHaveLength(1);
    expect(screen.getByText(OTHER_VIEW)).toBeInTheDocument();
    expect(engine.inputs).toEqual([]);
  });

  it("does not promote a claim from a matching owner frame whose JPEG is corrupt", async () => {
    const { engine } = await nonOwnerView();
    pressKey("Enter");
    await claimSettled(engine, 1);
    decoder.decode.mockRejectedValueOnce(new Error("Invalid JPEG"));
    engine.publish({ spatial_revision: "corrupt", data: "/9j/AA==" });
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Could not decode browser frame",
    );
    expectFrameInterestUnchanged(engine);
    expect(engine.inputs).toEqual([]);
    await publishAndPaint(engine, {
      spatial_input: false,
      spatial_revision: "display-only",
    });
    pressKey("Enter");
    sendText("not owner yet");
    await sleep(200);
    expect(engine.inputs).toEqual([]);
    expect(screen.getByText(TAKING)).toBeInTheDocument();
    await publishAndPaint(engine, {
      spatial_revision: "decoded",
    });
    await waitFor(() =>
      expect(screen.queryByText(TAKING)).not.toBeInTheDocument(),
    );
    pressKey("Enter");
    await waitFor(() => expect(engine.inputs).toHaveLength(1));
  });

  it("keeps a view display-only when a delayed owner frame follows a non-owner resize answer", async () => {
    const { engine } = await liveView();
    engine.setResizeReply((body) =>
      body.claim
        ? undefined
        : HttpResponse.json({
            applied: false,
            reason: "pane_owned_by_another_viewer",
          }),
    );
    sizes.a = { width: 800, height: 500 };
    fireEvent(window, new Event("resize"));
    expect(await screen.findByText(OTHER_VIEW)).toBeInTheDocument();
    await publishAndPaint(engine, {
      viewport: { width: 800, height: 500, device_scale_factor: 1 },
      spatial_revision: "delayed-owner",
    });
    await sleep(150);
    expect(screen.getByText(OTHER_VIEW)).toBeInTheDocument();
    sendText("not forwarded");
    expect(clickIn()).not.toHaveBeenCalled();
    await waitFor(() => expect(claims(engine)).toHaveLength(1));
    await sleep(200);
    expect(engine.inputs).toEqual([]);
  });

  it("stays display-only on stale ownership frames after the other view leaves until one gesture claims it back", async () => {
    const { engine } = await liveView();
    const oldEpoch = engine.ownerEpoch();
    engine.grantTo("other-view", OLD_OWNER);
    await publishAndPaint(engine, {});
    expect(await screen.findByText(OTHER_VIEW)).toBeInTheDocument();
    engine.leave("other-view");
    await publishAndPaint(engine, { owner_epoch: oldEpoch });
    await publishAndPaint(engine, { owner_epoch: oldEpoch });
    await sleep(150);
    expect(screen.getByText(OTHER_VIEW)).toBeInTheDocument();
    expect(engine.inputs).toEqual([]);

    pressKey("Enter");
    await claimSettled(engine, 1);
    expectFrameInterestUnchanged(engine);
    expect(engine.inputs).toEqual([]);
    await publishAndPaint(engine, {});
    await waitFor(() =>
      expect(screen.queryByText(TAKING)).not.toBeInTheDocument(),
    );
    expect(screen.queryByText(OTHER_VIEW)).not.toBeInTheDocument();
    pressKey("Enter");
    await waitFor(() =>
      expect(engine.inputs).toEqual([
        expect.objectContaining({ kind: "key", key: "Enter" }),
      ]),
    );
  });

  it("returns to display-only when its claim is answered by another owner", async () => {
    const { engine } = await nonOwnerView();
    engine.setResizeReply(() =>
      HttpResponse.json({
        applied: false,
        reason: "pane_owned_by_another_viewer",
      }),
    );
    pressKey("Enter");
    await waitFor(() => expect(claims(engine)).toHaveLength(1));
    await waitFor(() =>
      expect(screen.queryByText(TAKING)).not.toBeInTheDocument(),
    );
    expect(screen.getByText(OTHER_VIEW)).toBeInTheDocument();
    await publishAndPaint(engine, {
      viewport: { width: 800, height: 400, device_scale_factor: 1 },
      owner_viewer_id: engine.resizes[0].viewer_id,
      spatial_revision: "stale-owner",
    });
    await sleep(150);
    expect(screen.getByText(OTHER_VIEW)).toBeInTheDocument();
    expect(engine.inputs).toEqual([]);
  });
});

describe("Project browser pane: superseded resize answers", () => {
  it("closes the view when a superseded resize is answered gone", async () => {
    const { engine } = await liveView();
    let releaseGone: () => void = () => undefined;
    const gone = new Promise<void>((resolve) => {
      releaseGone = resolve;
    });
    let releaseNext: () => void = () => undefined;
    const next = new Promise<void>((resolve) => {
      releaseNext = resolve;
    });
    server.use(
      http.post("*/v1/browser/project/resize", async ({ request }) => {
        const body = (await request.json()) as ResizeBody;
        engine.resizes.push(body);
        if (body.height === 433) {
          await gone;
          return HttpResponse.json(
            { detail: "stale tab_id: no such tab" },
            { status: 410 },
          );
        }
        await next;
        return HttpResponse.json({ applied: true, reason: null });
      }),
    );
    try {
      sizes.a = { width: 800, height: 433 };
      fireEvent(window, new Event("resize"));
      await waitFor(() => expect(engine.resizes).toHaveLength(2));
      sizes.a = { width: 800, height: 453 };
      fireEvent(window, new Event("resize"));
      await sleep(50);
      releaseGone();
      expect(
        await screen.findByRole("heading", {
          name: "This browser tab is closed",
        }),
      ).toBeInTheDocument();
    } finally {
      releaseNext();
    }
  });
});

describe("Project browser pane: causes without a painted frame", () => {
  it("names a background pane", async () => {
    const engine = paneEngine();
    engine.render(
      <PaneSurfaceActivityProvider active={false}>
        <ProjectBrowserTabSurface tabId="tab-b" />
      </PaneSurfaceActivityProvider>,
    );
    expect(await screen.findByText(BACKGROUND)).toBeInTheDocument();
    await sleep(100);
    expect(engine.resizes).toEqual([]);
    expect(engine.bus.has(frameKey)).toBe(false);
    expect(engine.frameControls()).toEqual([]);
  });

  it("names a hidden window", async () => {
    Object.defineProperty(document, "visibilityState", {
      configurable: true,
      value: "hidden",
    });
    const engine = paneEngine();
    engine.render();
    expect(await screen.findByText(HIDDEN)).toBeInTheDocument();
    await sleep(100);
    expect(engine.bus.has(frameKey)).toBe(false);
    expect(engine.frameControls()).toEqual([]);
  });

  it("names a slot without room and sends no resize", async () => {
    sizes.a = { width: 0, height: 0 };
    const engine = paneEngine();
    engine.render();
    expect(await screen.findByText(NO_ROOM)).toBeInTheDocument();
    await sleep(100);
    expect(engine.resizes).toEqual([]);
    expect(engine.bus.has(frameKey)).toBe(false);
    expect(engine.frameControls()).toEqual([]);
  });

  it("names a pending resize", async () => {
    const engine = paneEngine();
    let releaseResize: () => void = () => undefined;
    const held = new Promise<void>((resolve) => {
      releaseResize = resolve;
    });
    server.use(
      http.post("*/v1/browser/project/resize", async () => {
        await held;
        return HttpResponse.json({ applied: true, reason: null });
      }),
    );
    engine.render();
    try {
      expect(await screen.findByText(RESIZING)).toBeInTheDocument();
      expect(engine.bus.has(frameKey)).toBe(false);
      expect(engine.frameControls()).toEqual([]);
    } finally {
      releaseResize();
    }
    await engine.waitForFrameInterest();
  });

  it("names a resize blocked by a busy tab", async () => {
    const engine = paneEngine();
    engine.setResizeReply(() =>
      HttpResponse.json(
        { detail: "this tab is busy with a browser tool", code: "tab_busy" },
        { status: 409 },
      ),
    );
    engine.render();
    expect(await screen.findByText(TAB_BUSY)).toBeInTheDocument();
    expect(engine.bus.has(frameKey)).toBe(false);
    expect(engine.frameControls()).toEqual([]);
  });

  it("keeps waiting for the first frame when the frame topic is temporarily unavailable", async () => {
    const engine = paneEngine();
    const { store } = engine.render();
    await waitFor(() => expect(engine.resizes).toHaveLength(1));
    await engine.waitForFrameInterest();
    engine.bus.unavailable(frameKey);
    await waitFor(() =>
      expect(store.getState().eventBus.byKey[frameKeyId]?.error?.code).toBe(
        "unavailable",
      ),
    );
    expect(
      await screen.findByText("Waiting for a browser frame…"),
    ).toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });
});

describe("Project browser pane: frame delivery", () => {
  it("subscribes to its tab's frame topic and routes input with the resize viewer id", async () => {
    const { engine } = await liveView();
    expectFrameInterestUnchanged(engine);
    const initialResize = engine.resizes[0];
    expect(initialResize).toMatchObject({
      runtime_id: "runtime-a",
      tab_id: "tab-b",
      width: 800,
      height: 400,
      viewer_id: expect.stringMatching(/^[A-Za-z0-9_-]{1,64}$/) as unknown,
    });
    const viewer = initialResize.viewer_id;
    for (const spatial_revision of ["second", "third"]) {
      const shown = image();
      engine.publish({ spatial_revision });
      await waitFor(() => expect(image()).not.toBe(shown));
      await waitFor(() => expect(sink()).toBeEnabled());
    }
    fireEvent.keyDown(sink(), { key: "Enter" });
    await waitFor(() =>
      expect(engine.inputs).toEqual([
        expect.objectContaining({ kind: "key", viewer_id: viewer }),
      ]),
    );
  });

  it("decodes the received frame once and presents it after the next animation frame", async () => {
    const pending: FrameRequestCallback[] = [];
    vi.spyOn(globalThis, "requestAnimationFrame").mockImplementation(
      (callback) => {
        pending.push(callback);
        return pending.length;
      },
    );
    vi.spyOn(globalThis, "cancelAnimationFrame").mockImplementation(
      () => undefined,
    );
    const engine = paneEngine();
    engine.render();
    await engine.waitForFrameInterest();
    engine.publish();
    await waitFor(() => expect(pending).toHaveLength(1));
    expect(decoder.decode).not.toHaveBeenCalled();
    expect(
      screen.queryByRole("img", { name: "Browser page" }),
    ).not.toBeInTheDocument();
    act(() => {
      for (const callback of pending.splice(0)) callback(performance.now());
    });
    expect(
      await screen.findByRole("img", { name: "Browser page" }),
    ).toBeInTheDocument();
    expect(decoder.decode).toHaveBeenCalledTimes(1);
  });

  it("keeps the 32-item input bound while merging a compatible wheel into a full queue", async () => {
    const { engine } = await liveView();
    const img = image();
    placeImage(img);
    const release = engine.holdInputs();
    const wheel = (deltaY: number) => {
      const event = new WheelEvent("wheel", {
        bubbles: true,
        cancelable: true,
        deltaY,
      });
      Object.defineProperty(event, "clientX", { value: 400 });
      Object.defineProperty(event, "clientY", { value: 200 });
      fireEvent(img, event);
    };
    sendText("held");
    await waitFor(() => expect(engine.inputs).toHaveLength(1));
    for (let i = 0; i < 30; i++) sendText(`queued ${i}`);
    wheel(40);
    wheel(60);
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    sendText("over the bound");
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Browser input queue is full. Wait for the page to catch up.",
    );
    release();
    await waitFor(() => expect(engine.inputs).toHaveLength(32));
    await sleep(100);
    expect(engine.inputs).toHaveLength(32);
    expect(engine.inputs[31]).toMatchObject({ kind: "wheel", dy: 100 });
    expect(engine.inputs.some((input) => input.text === "over the bound")).toBe(
      false,
    );
  });

  it("never coalesces wheels across a modifier change, a key or a new spatial revision", async () => {
    const { engine } = await liveView();
    const first = image();
    placeImage(first);
    const releaseFirst = engine.holdInputs();
    wheelOn(first, 100);
    await waitFor(() => expect(engine.inputs).toHaveLength(1));
    wheelOn(first, 10);
    wheelOn(first, 20, { shiftKey: true });
    wheelOn(first, 30, { shiftKey: true });
    wheelOn(first, 5, { shiftKey: true, altKey: true });
    fireEvent.keyDown(sink(), { key: "ArrowDown" });
    wheelOn(first, 40, { shiftKey: true });
    releaseFirst();
    await waitFor(() => expect(engine.inputs).toHaveLength(6));
    await sleep(100);
    const summary = () =>
      engine.inputs.map((input) =>
        input.kind === "wheel"
          ? `wheel ${String(input.dy)} ${(
              (input.modifiers as string[] | undefined) ?? []
            ).join("+")}`
          : `${String(input.kind)} ${String(input.key)}`,
      );
    expect(summary()).toEqual([
      "wheel 100 ",
      "wheel 10 ",
      "wheel 50 Shift",
      "wheel 5 Alt+Shift",
      "key ArrowDown",
      "wheel 40 Shift",
    ]);

    const releaseSecond = engine.holdInputs();
    wheelOn(first, 7);
    await waitFor(() => expect(engine.inputs).toHaveLength(7));
    wheelOn(first, 8);
    engine.publish({ spatial_revision: "next-revision" });
    await waitFor(() => expect(image()).not.toBe(first));
    const next = image();
    placeImage(next);
    wheelOn(next, 9);
    releaseSecond();
    await waitFor(() => expect(engine.inputs).toHaveLength(9));
    await sleep(100);
    expect(summary().slice(6)).toEqual(["wheel 7 ", "wheel 8 ", "wheel 9 "]);
    expect(engine.inputs[7]).toMatchObject({
      spatial_revision: "next-revision",
    });
    expect(engine.inputs[8]).toMatchObject({
      spatial_revision: "next-revision",
    });
  });

  it("coalesces compatible wheels behind an outstanding wheel but never across a click or another position", async () => {
    const { engine } = await liveView();
    const img = image();
    placeImage(img);
    const release = engine.holdInputs();
    const wheel = (clientX: number, clientY: number, deltaY: number) => {
      const event = new WheelEvent("wheel", {
        bubbles: true,
        cancelable: true,
        deltaY,
      });
      Object.defineProperty(event, "clientX", { value: clientX });
      Object.defineProperty(event, "clientY", { value: clientY });
      fireEvent(img, event);
    };
    wheel(400, 200, 100);
    await waitFor(() => expect(engine.inputs).toHaveLength(1));
    wheel(402, 201, 100);
    wheel(401, 199, 50);
    fireEvent.mouseDown(img, {
      clientX: 400,
      clientY: 200,
      button: 0,
      buttons: 1,
    });
    fireEvent.mouseUp(window, {
      clientX: 400,
      clientY: 200,
      button: 0,
      buttons: 0,
    });
    wheel(400, 200, 30);
    wheel(100, 50, 20);
    release();
    await waitFor(() => expect(engine.inputs).toHaveLength(5));
    await sleep(100);
    expect(
      engine.inputs.map(({ kind, dy, x, y, events }) => {
        const [first] = (events ?? [{ x, y }]) as { x: unknown; y: unknown }[];
        return {
          kind,
          dy,
          x: Math.round(Number(first.x)),
          y: Math.round(Number(first.y)),
        };
      }),
    ).toEqual([
      { kind: "wheel", dy: 100, x: 400, y: 200 },
      { kind: "wheel", dy: 150, x: 402, y: 201 },
      { kind: "pointer", dy: undefined, x: 400, y: 200 },
      { kind: "wheel", dy: 30, x: 400, y: 200 },
      { kind: "wheel", dy: 20, x: 100, y: 50 },
    ]);
    expect(engine.inputs[2]).toMatchObject({ events: pointerClick(400, 200) });
  });
});

describe("Project browser pane: pointer presses through the input queue", () => {
  type PointerBody = InputBody & {
    events: {
      phase: string;
      button: string;
      buttons: number;
      x: number;
      y: number;
    }[];
  };
  const pointerInputs = (engine: ReturnType<typeof paneEngine>) =>
    engine.inputs.filter(
      (input): input is PointerBody => input.kind === "pointer",
    );
  const pointerEvents = (engine: ReturnType<typeof paneEngine>) =>
    pointerInputs(engine).flatMap((input) => input.events);
  const press = (img: HTMLElement, clientX = 400, clientY = 200) =>
    fireEvent.mouseDown(img, { clientX, clientY, button: 0, buttons: 1 });
  const lift = (clientX = 400, clientY = 200) =>
    fireEvent.mouseUp(window, { clientX, clientY, button: 0, buttons: 0 });
  const accepted = (body: InputBody) =>
    HttpResponse.json(
      {
        ok: true,
        runtime_id: body.runtime_id,
        tab_id: body.tab_id,
        input_delivery: "sent",
        input: health(1),
      },
      { status: 202 },
    );
  const staleFrame = () =>
    HttpResponse.json({ detail: STALE, code: "stale_frame" }, { status: 409 });

  it("never releases a button whose press the engine refused", async () => {
    const { engine } = await liveView();
    const img = image();
    placeImage(img);
    engine.setInputReply(staleFrame);
    const release = engine.holdInputs();
    press(img);
    await waitFor(() => expect(pointerInputs(engine)).toHaveLength(1));
    lift();
    await sleep(100);
    release();
    sendText("after refusal");
    await waitFor(() =>
      expect(engine.inputs.at(-1)?.text).toBe("after refusal"),
    );
    expect(pointerEvents(engine).map((event) => event.phase)).toEqual([
      "down",
      "down",
    ]);
    expect(pointerInputs(engine)[1]).not.toHaveProperty("spatial_revision");
    expect(screen.queryByText(STALE_HINT)).not.toBeInTheDocument();
  });

  it("never lets a late refused release end a newer press of the same button", async () => {
    const { engine } = await liveView();
    const img = image();
    placeImage(img);
    press(img, 100, 50);
    await waitFor(() => expect(pointerInputs(engine)).toHaveLength(1));
    await sleep(50);
    let refuse = true;
    engine.setInputReply((body) => {
      if (!refuse || body.kind !== "pointer") return accepted(body);
      refuse = false;
      return staleFrame();
    });
    const release = engine.holdInputs();
    lift(100, 50);
    await waitFor(() => expect(pointerInputs(engine)).toHaveLength(2));
    press(img, 300, 100);
    await sleep(100);
    release();
    await waitFor(() =>
      expect(pointerEvents(engine)).toContainEqual(
        expect.objectContaining({ phase: "down", x: 300, y: 100 }),
      ),
    );
    await sleep(300);
    const second = pointerEvents(engine).findIndex(
      (event) => event.phase === "down" && event.x === 300,
    );
    expect(
      pointerEvents(engine)
        .slice(0, second)
        .filter((event) => event.phase === "up")
        .map(({ x, y }) => [x, y]),
    ).toEqual([
      [100, 50],
      [100, 50],
    ]);
    expect(pointerEvents(engine).slice(second + 1)).toEqual([]);
    lift(300, 100);
    await waitFor(() =>
      expect(pointerEvents(engine).slice(second + 1)).toEqual([
        expect.objectContaining({ phase: "up", x: 300, y: 100, buttons: 0 }),
      ]),
    );
  });

  it("releases a held button when the window is hidden, while ordinary input stays refused", async () => {
    const { engine } = await liveView();
    const img = image();
    placeImage(img);
    press(img, 100, 50);
    await waitFor(() => expect(pointerInputs(engine)).toHaveLength(1));
    await sleep(50);
    Object.defineProperty(document, "visibilityState", {
      configurable: true,
      value: "hidden",
    });
    fireEvent(document, new Event("visibilitychange"));
    await waitFor(() => expect(pointerInputs(engine)).toHaveLength(2));
    const cleanup = pointerInputs(engine)[1];
    expect(cleanup.events).toEqual([
      expect.objectContaining({
        phase: "up",
        button: "left",
        buttons: 0,
        x: 100,
        y: 50,
      }),
    ]);
    expect(cleanup).not.toHaveProperty("spatial_revision");
    sendText("while hidden");
    await sleep(200);
    expect(engine.inputs.filter((input) => input.kind !== "pointer")).toEqual(
      [],
    );
    expect(pointerInputs(engine)).toHaveLength(2);
  });

  it("lets go of a press whose answer is still pending when the window loses focus, before a later press", async () => {
    const { engine } = await liveView();
    const img = image();
    placeImage(img);
    const release = engine.holdInputs();
    press(img, 100, 50);
    await waitFor(() => expect(pointerInputs(engine)).toHaveLength(1));
    fireEvent(window, new Event("blur"));
    fireEvent.mouseDown(img, {
      clientX: 300,
      clientY: 100,
      button: 1,
      buttons: 4,
    });
    await sleep(100);
    release();
    await waitFor(() => expect(pointerInputs(engine)).toHaveLength(3));
    await sleep(200);
    expect(
      pointerInputs(engine).map((input) =>
        input.events.map(({ phase, button, buttons, x, y }) => [
          phase,
          button,
          buttons,
          x,
          y,
        ]),
      ),
    ).toEqual([
      [["down", "left", 1, 100, 50]],
      [["up", "left", 0, 100, 50]],
      [["down", "middle", 4, 300, 100]],
    ]);
  });

  it("keeps a drag's sharp corner while an earlier response is held", async () => {
    const { engine } = await liveView();
    const img = image();
    placeImage(img);
    const release = engine.holdInputs();
    press(img, 10, 10);
    for (let x = 20; x <= 200; x += 10)
      fireEvent.mouseMove(window, { clientX: x, clientY: 10, buttons: 1 });
    for (let y = 20; y <= 200; y += 10)
      fireEvent.mouseMove(window, { clientX: 200, clientY: y, buttons: 1 });
    lift(200, 200);
    await waitFor(() => expect(pointerInputs(engine)).toHaveLength(1));
    await sleep(100);
    release();
    await waitFor(() =>
      expect(pointerEvents(engine).at(-1)).toMatchObject({ phase: "up" }),
    );
    expect(
      pointerInputs(engine).every((input) => input.events.length <= 16),
    ).toBe(true);
    expect(pointerEvents(engine)).toContainEqual(
      expect.objectContaining({ phase: "move", x: 200, y: 10 }),
    );
    expect(pointerEvents(engine)).toHaveLength(40);
  });
});

describe("Project browser pane: viewer release", () => {
  const RESUME = "Paused - click to resume";
  const released = (viewerId: string | undefined) => ({
    runtime_id: "runtime-a",
    tab_id: "tab-b",
    viewer_id: viewerId,
  });
  const setVisibility = (value: "hidden" | "visible") => {
    Object.defineProperty(document, "visibilityState", {
      configurable: true,
      value,
    });
    fireEvent(document, new Event("visibilitychange"));
  };

  it("releases the viewer once when the page goes away", async () => {
    const { engine, unmount } = await liveView();
    const viewerId = engine.resizes[0].viewer_id;
    expect(engine.releases).toEqual([]);
    fireEvent(window, new Event("pagehide"));
    await waitFor(() => expect(engine.releases).toEqual([released(viewerId)]));
    fireEvent(window, new Event("pagehide"));
    unmount();
    await sleep(100);
    expect(engine.releases).toEqual([released(viewerId)]);
  });

  it("releases the viewer while the window is hidden and announces it again with a resize on return", async () => {
    const { engine } = await liveView();
    await engine.resizeSettled();
    const viewerId = engine.resizes[0].viewer_id;
    expect(engine.resizes).toHaveLength(1);

    setVisibility("hidden");
    await engine.waitForFrameInterest(false);
    await waitFor(() => expect(engine.releases).toEqual([released(viewerId)]));
    setVisibility("hidden");
    await sleep(100);
    expect(engine.releases).toHaveLength(1);
    expect(engine.resizes).toHaveLength(1);

    setVisibility("visible");
    await engine.waitForFrameInterest();
    await waitFor(() => expect(engine.resizes).toHaveLength(2));
    expect(engine.resizes[1]).toMatchObject({
      viewer_id: viewerId,
      tab_id: "tab-b",
      width: 800,
      height: 400,
    });
    expect(engine.resizes[1].claim).toBeUndefined();
    expect(engine.releases).toHaveLength(1);
    engine.publish();
    await waitFor(() => expect(sink()).toBeEnabled());
    expect(screen.queryByText(OTHER_VIEW)).toBeNull();

    setVisibility("hidden");
    await waitFor(() =>
      expect(engine.releases).toEqual([released(viewerId), released(viewerId)]),
    );
  });

  it("releases a viewer the live-stream budget pauses and announces it again when it resumes", async () => {
    const engine = paneEngine();
    const a = engine.render(view("a"));
    await engine.waitForFrameInterest();
    const b = render(view("b"), { store: a.store });
    await waitFor(() => expect(engine.resizes).toHaveLength(2));
    const c = render(view("c"), { store: a.store });
    await engine.resizeSettled();
    const viewerA = engine.resizes[0].viewer_id;
    const viewerB = engine.resizes[1].viewer_id;
    expect(
      within(c.container).getByRole("button", { name: RESUME }),
    ).toBeInTheDocument();
    await sleep(100);
    expect(engine.resizes).toHaveLength(2);
    expect(engine.releases).toEqual([]);

    fireEvent.click(within(c.container).getByRole("button", { name: RESUME }));
    expect(
      await within(a.container).findByRole("button", { name: RESUME }),
    ).toBeInTheDocument();
    await waitFor(() => expect(engine.releases).toEqual([released(viewerA)]));
    await waitFor(() => expect(engine.resizes).toHaveLength(3));
    const viewerC = engine.resizes[2].viewer_id;
    expect(viewerC).not.toBe(viewerA);
    expect(viewerC).not.toBe(viewerB);

    fireEvent.click(within(a.container).getByRole("button", { name: RESUME }));
    expect(
      await within(b.container).findByRole("button", { name: RESUME }),
    ).toBeInTheDocument();
    await waitFor(() =>
      expect(engine.releases).toEqual([released(viewerA), released(viewerB)]),
    );
    await waitFor(() => expect(engine.resizes).toHaveLength(4));
    expect(engine.resizes[3]).toMatchObject({
      viewer_id: viewerA,
      width: 800,
      height: 400,
    });
    expect(engine.resizes[3].claim).toBeUndefined();
    await sleep(100);
    expect(engine.releases).toHaveLength(2);
  }, 20_000);
});
