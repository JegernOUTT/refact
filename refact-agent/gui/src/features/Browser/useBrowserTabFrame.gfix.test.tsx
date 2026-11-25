import { act as testingAct } from "@testing-library/react";
import type { act as reactDomAct } from "react-dom/test-utils";
import { http, HttpResponse } from "msw";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ReactElement } from "react";
import {
  browserEventBus,
  browserFrame,
  browserResourceKey,
  mockFrameDecoder,
} from "../../__fixtures__/browserEventBus";
import type { AppStore } from "../../app/store";
import { QueryStatus } from "@reduxjs/toolkit/query";
import type {
  ProjectBrowserFrame,
  ProjectBrowserInputRequest,
} from "../../services/refact/browser";
import { subscribeToBus } from "../../services/refact/eventBus/store";
import { server } from "../../utils/mockServer";
import { configure, fireEvent, render, waitFor } from "../../utils/test-utils";
import {
  selectBrowserStatusProjection,
  selectProjectBrowserStatus,
} from "./browserViews";
import { useProjectBrowserProjection } from "./useProjectBrowserStatus";
import { useBrowserTabFrame } from "./useBrowserTabFrame";

const act = testingAct as typeof reactDomAct;

configure({ asyncUtilTimeout: 5000 });
vi.setConfig({ testTimeout: 15_000 });

const RUNTIME = "runtime-a";
const TAB = "tab-b";
const FRAME_KEY = browserResourceKey("browser.frame", TAB);
const TOOL_VIEWPORT =
  "The agent set this tab's viewport; the pane follows it until the agent resets it";
const CAPTURE_PENDING_HINT = "The page is being captured; try again";
const CAPTURE_PENDING =
  "the browser view is being captured; the input was not sent";
const CAPTURE_UNRESOLVED =
  "the browser view could not be verified; close and reopen the tab if this persists; the input was not sent";
const OLD_OWNER = { width: 600, height: 300, device_scale_factor: 1 };
const OUR_PANE = { width: 800, height: 500, device_scale_factor: 1 };
const TOOL = { width: 1280, height: 720, device_scale_factor: 1 };

type Size = { width: number; height: number; device_scale_factor: number };
type ResizeBody = Size & {
  runtime_id: string;
  tab_id: string;
  viewer_id?: string;
  claim?: boolean;
};
type InputBody = Record<string, unknown> & {
  kind?: string;
  key?: string;
  viewer_id?: string;
};

const tab = (tabId: string, override?: boolean) => ({
  tab_id: tabId,
  url: `https://example.test/${tabId}`,
  title: tabId,
  active: false,
  name: null,
  opened_by_chat: null,
  last_chat: null,
  last_used_ms: null,
  ...(override === undefined ? {} : { tool_viewport_override: override }),
});
const statusWith = (
  override: boolean | undefined,
  extra: Record<string, unknown> = {},
) => ({
  project_id: "test-project",
  running: true,
  connected: true,
  runtime_id: RUNTIME,
  active_tab: "tab-a",
  tabs: [tab("tab-a"), tab(TAB, override)],
  ...extra,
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

const key = (name: string): ProjectBrowserInputRequest => ({
  runtime_id: RUNTIME,
  tab_id: TAB,
  kind: "key",
  key: name,
  modifiers: [],
});
const click = (revision: string | undefined): ProjectBrowserInputRequest => ({
  runtime_id: RUNTIME,
  tab_id: TAB,
  kind: "click",
  button: "left",
  x: 400,
  y: 200,
  spatial_revision: revision,
});

const sleep = (ms: number) =>
  act(() => new Promise<void>((resolve) => setTimeout(resolve, ms)));

let size: { width: number; height: number };
let decoder: ReturnType<typeof mockFrameDecoder>;
const originalInnerWidth = window.innerWidth;
const originalInnerHeight = window.innerHeight;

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
  renderedNotices = [];
  decoder = mockFrameDecoder();
  size = { width: 800, height: 400 };
  setWindowSize(1024, 768);
  Object.defineProperty(HTMLElement.prototype, "clientWidth", {
    configurable: true,
    get: () => size.width,
  });
  Object.defineProperty(HTMLElement.prototype, "clientHeight", {
    configurable: true,
    get: () => size.height,
  });
  Object.defineProperty(window, "devicePixelRatio", {
    configurable: true,
    get: () => 1,
  });
});

afterEach(() => {
  Reflect.deleteProperty(HTMLElement.prototype, "clientWidth");
  Reflect.deleteProperty(HTMLElement.prototype, "clientHeight");
  Reflect.deleteProperty(window, "devicePixelRatio");
  setWindowSize(originalInnerWidth, originalInnerHeight);
  vi.restoreAllMocks();
});

let rendered: ReturnType<typeof useBrowserTabFrame> | undefined;
let renderedNotices: (string | undefined)[] = [];
const view = () => {
  if (!rendered) throw new Error("the harness is not rendered");
  return rendered;
};

function Harness({ tabId = TAB }: { tabId?: string }) {
  const { status } = useProjectBrowserProjection();
  rendered = useBrowserTabFrame(tabId, status, true, false, false);
  renderedNotices.push(rendered.toolViewportNotice);
  return <div ref={rendered.slot} />;
}

const resizeWindowTo = (next: { width: number; height: number }) => {
  size = next;
  fireEvent(window, new Event("resize"));
};

function engineDouble({ epochs = true }: { epochs?: boolean } = {}) {
  const bus = browserEventBus(statusWith(false));
  let applied: Size | undefined;
  let owner: string | undefined;
  let epoch = 0;
  let clock = 0;
  let viewerId: string | undefined;
  const overrideTabs = new Set<string>();
  const viewers = new Map<
    string,
    { seen: number; desired?: Size; interacted?: number }
  >();
  const resizes: ResizeBody[] = [];
  const inputs: InputBody[] = [];
  const received: string[] = [];
  let resizeGate: Promise<void> | undefined;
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
    epoch += 1;
    const desired = next ? viewers.get(next)?.desired : undefined;
    if (desired) applied = desired;
  };
  const stamp = (viewerId: string | undefined) =>
    epochs && viewerId !== undefined ? { owner_epoch: epoch } : {};
  const replyToResize = (body: ResizeBody): Response => {
    viewerId = body.viewer_id;
    const custom = resizeReply(body);
    if (custom) return custom;
    const requested = {
      width: body.width,
      height: body.height,
      device_scale_factor: body.device_scale_factor,
    };
    if (body.viewer_id === undefined) {
      applied = requested;
      return HttpResponse.json({ applied: true, reason: null });
    }
    const viewer = see(body.viewer_id);
    viewer.desired = requested;
    if (body.claim) viewer.interacted = ++clock;
    elect();
    if (owner !== body.viewer_id)
      return HttpResponse.json({
        applied: false,
        reason: "pane_owned_by_another_viewer",
        ...stamp(body.viewer_id),
      });
    if (overrideTabs.has(body.tab_id))
      return HttpResponse.json({
        applied: false,
        reason: "tool_viewport_override_active",
        ...stamp(body.viewer_id),
      });
    applied = requested;
    return HttpResponse.json({
      applied: true,
      reason: null,
      ...stamp(body.viewer_id),
    });
  };
  server.use(
    http.post("*/v1/browser/project/resize", async ({ request }) => {
      const body = (await request.json()) as ResizeBody;
      resizes.push(body);
      const response = replyToResize(body);
      if (resizeGate) await resizeGate;
      return response;
    }),
    http.post("*/v1/browser/project/input", async ({ request }) => {
      const body = (await request.json()) as InputBody;
      inputs.push(body);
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
    received,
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
          owner_viewer_id: owner,
          ...stamp(viewerId),
          ...overrides,
        }),
      );
    },
    setStatus: bus.status,
    holdResizes: () => {
      let release: () => void = () => undefined;
      resizeGate = new Promise<void>((resolve) => {
        release = resolve;
      });
      return () => {
        resizeGate = undefined;
        release();
      };
    },
    setOverrideActive: (active: boolean, tabId: string = TAB) => {
      if (active) overrideTabs.add(tabId);
      else overrideTabs.delete(tabId);
    },
    grantTo: (viewerId: string, pane: Size) => {
      const viewer = see(viewerId);
      viewer.desired = pane;
      viewer.interacted = ++clock;
      elect();
    },
    leave: (viewerId: string) => {
      viewers.delete(viewerId);
      elect();
    },
    setResizeReply: (reply: (body: ResizeBody) => Response | undefined) => {
      resizeReply = reply;
    },
    setInputReply: (reply: (body: InputBody) => Response) => {
      inputReply = reply;
    },
  };
}

type Engine = ReturnType<typeof engineDouble>;

let stopObservingFrames: (() => void) | undefined;
afterEach(() => stopObservingFrames?.());

function mount(engine: Engine, ui: ReactElement = <Harness />) {
  const mounted = render(ui);
  engine.bus.start(mounted.store);
  return mounted;
}

function waitForFrameInterest(engine: Engine) {
  return waitFor(() => expect(engine.bus.has(FRAME_KEY)).toBe(true));
}

function observeFrameReceipts(engine: Engine, store: AppStore) {
  stopObservingFrames = store.dispatch(
    subscribeToBus({ topic: "browser.frame", resource_id: TAB }, (frame) => {
      if (frame.type === "snapshot") engine.received.push(frame.seq);
    }),
  );
}

async function firstFrame(engine: Engine) {
  await waitForFrameInterest(engine);
  engine.publish();
  await waitFor(() => expect(view().frame).toBeDefined());
  await waitFor(() => expect(view().frameInputEnabled).toBe(true));
}

const claims = (engine: Engine) =>
  engine.resizes.filter((resize) => resize.claim === true);

describe("tool viewport indicator: the newest observation wins", () => {
  it("clears when a fresh status that never reported the override follows a positive resize answer", async () => {
    const engine = engineDouble();
    mount(engine);
    await firstFrame(engine);
    expect(view().toolViewportNotice).toBeUndefined();

    engine.setOverrideActive(true);
    resizeWindowTo({ width: 700, height: 400 });
    await waitFor(() => expect(view().toolViewportNotice).toBe(TOOL_VIEWPORT));

    engine.setOverrideActive(false);
    engine.setStatus(statusWith(false));
    await waitFor(() => expect(view().toolViewportNotice).toBeUndefined());
  });

  it("returns when a fresh status that already reported the override follows a negative resize answer", async () => {
    const engine = engineDouble();
    engine.setStatus(statusWith(true));
    engine.setOverrideActive(true);
    mount(engine);
    await firstFrame(engine);
    await waitFor(() => expect(view().toolViewportNotice).toBe(TOOL_VIEWPORT));

    engine.setOverrideActive(false);
    resizeWindowTo({ width: 700, height: 400 });
    await waitFor(() => expect(view().toolViewportNotice).toBeUndefined());

    engine.setOverrideActive(true);
    engine.setStatus(statusWith(true));
    await waitFor(() => expect(view().toolViewportNotice).toBe(TOOL_VIEWPORT));
  });

  it("does not let a cached busy snapshot outrank a newer resize answer", async () => {
    const engine = engineDouble();
    const { store } = mount(engine);
    await firstFrame(engine);
    engine.setOverrideActive(true);
    resizeWindowTo({ width: 700, height: 400 });
    await waitFor(() => expect(view().toolViewportNotice).toBe(TOOL_VIEWPORT));

    engine.setStatus(statusWith(false, { busy: true }));
    await waitFor(() =>
      expect(selectProjectBrowserStatus(store.getState())?.busy).toBe(true),
    );
    expect(view().toolViewportNotice).toBe(TOOL_VIEWPORT);

    engine.setStatus(statusWith(false));
    await waitFor(() => expect(view().toolViewportNotice).toBeUndefined());
  });
});

describe("pane claim: promotion is tied to the frame that qualified it", () => {
  async function confirmedClaim() {
    const engine = engineDouble();
    engine.grantTo("other-view", OLD_OWNER);
    const { store } = mount(engine);
    await waitForFrameInterest(engine);
    engine.publish();
    await waitFor(() => expect(view().frame?.display).toBe("other_view"));
    const controlsBefore = engine.bus.controls.length;
    const resizeBefore = lastFulfilledResize(store);
    act(() => view().claimPane());
    await waitFor(() => expect(claims(engine)).toHaveLength(1));
    await waitForNewResize(store, resizeBefore);
    await waitFor(() =>
      expect(view().notice).toBe("Taking control of this tab here…"),
    );
    expect(engine.bus.has(FRAME_KEY)).toBe(true);
    expect(engine.bus.controls).toHaveLength(controlsBefore);
    observeFrameReceipts(engine, store);
    return { engine };
  }

  it.each([
    [
      "is display-only",
      { spatial_input: false, spatial_revision: "", title: "Display only" },
    ],
    [
      "has a foreign geometry",
      { viewport: { width: 700, height: 400, device_scale_factor: 1 } },
    ],
  ] as const)(
    "does not promote when a newer frame of the same owner %s before the qualifying decode completes",
    async (_name, newer) => {
      const { engine } = await confirmedClaim();
      let finishFirst: () => void = () => undefined;
      let finishSecond: () => void = () => undefined;
      decoder.decode.mockImplementationOnce(
        () =>
          new Promise<void>((resolve) => {
            finishFirst = resolve;
          }),
      );
      decoder.decode.mockImplementationOnce(
        () =>
          new Promise<void>((resolve) => {
            finishSecond = resolve;
          }),
      );
      const decodes = decoder.decode.mock.calls.length;
      const receipts = engine.received.length;
      const frameBefore = view().frame?.spatial_revision;
      engine.publish({ spatial_revision: "qualifying" });
      await waitFor(() =>
        expect(decoder.decode).toHaveBeenCalledTimes(decodes + 1),
      );
      engine.publish({ spatial_revision: "newer", ...newer });
      await waitFor(() => expect(engine.received).toHaveLength(receipts + 2));
      act(() => finishFirst());
      await waitFor(() =>
        expect(decoder.decode).toHaveBeenCalledTimes(decodes + 2),
      );
      expect(view().frame?.spatial_revision).toBe(frameBefore);
      expect(view().frame?.display).toBe("claiming");
      act(() => {
        void view().sendInput(key("Enter"));
      });
      await sleep(200);
      expect(engine.inputs).toEqual([]);

      act(() => finishSecond());
      await waitFor(() => {
        expect(view().frame?.spatial_revision).toBe(
          "spatial_revision" in newer ? newer.spatial_revision : "newer",
        );
        if ("title" in newer) expect(view().frame?.title).toBe(newer.title);
      });
      expect(view().frame?.display).toBe("claiming");

      engine.publish({ spatial_revision: "qualifying-2" });
      await waitFor(() =>
        expect(view().frame?.spatial_revision).toBe("qualifying-2"),
      );
      await waitFor(() => expect(view().frame?.display).toBeUndefined());
      act(() => {
        void view().sendInput(key("Enter"));
      });
      await waitFor(() =>
        expect(engine.inputs).toEqual([
          expect.objectContaining({ kind: "key", key: "Enter" }),
        ]),
      );
    },
  );

  it("does not promote with an older frame when a newer qualifying frame carries another spatial revision", async () => {
    const { engine } = await confirmedClaim();
    let finishFirst: () => void = () => undefined;
    let finishSecond: () => void = () => undefined;
    decoder.decode.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          finishFirst = resolve;
        }),
    );
    decoder.decode.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          finishSecond = resolve;
        }),
    );
    const decodes = decoder.decode.mock.calls.length;
    const receipts = engine.received.length;
    const frameBefore = view().frame?.spatial_revision;
    engine.publish({ spatial_revision: "qualifying" });
    await waitFor(() =>
      expect(decoder.decode).toHaveBeenCalledTimes(decodes + 1),
    );
    engine.publish({ spatial_revision: "qualifying-too" });
    await waitFor(() => expect(engine.received).toHaveLength(receipts + 2));
    act(() => finishFirst());
    await waitFor(() =>
      expect(decoder.decode).toHaveBeenCalledTimes(decodes + 2),
    );
    expect(view().frame?.spatial_revision).toBe(frameBefore);
    expect(view().frame?.display).toBe("claiming");
    act(() => {
      void view().sendInput(key("Enter"));
    });
    await sleep(200);
    expect(engine.inputs).toEqual([]);

    act(() => finishSecond());
    await waitFor(() =>
      expect(view().frame?.spatial_revision).toBe("qualifying-too"),
    );
    await waitFor(() => expect(view().frame?.display).toBeUndefined());
    act(() => {
      void view().sendInput(key("Enter"));
    });
    await waitFor(() =>
      expect(engine.inputs).toEqual([
        expect.objectContaining({ kind: "key", key: "Enter" }),
      ]),
    );
  });

  it("promotes with an older frame when the newer frame carries the identical spatial fence", async () => {
    const { engine } = await confirmedClaim();
    let finishFirst: () => void = () => undefined;
    decoder.decode.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          finishFirst = resolve;
        }),
    );
    decoder.decode.mockImplementationOnce(
      () => new Promise<void>(() => undefined),
    );
    const decodes = decoder.decode.mock.calls.length;
    const receipts = engine.received.length;
    engine.publish({ spatial_revision: "qualifying" });
    await waitFor(() =>
      expect(decoder.decode).toHaveBeenCalledTimes(decodes + 1),
    );
    engine.publish({ spatial_revision: "qualifying" });
    await waitFor(() => expect(engine.received).toHaveLength(receipts + 2));
    act(() => finishFirst());
    await waitFor(() =>
      expect(view().frame?.spatial_revision).toBe("qualifying"),
    );
    await waitFor(() => expect(view().frame?.display).toBeUndefined());
    act(() => {
      void view().sendInput(key("Enter"));
    });
    await waitFor(() => expect(engine.inputs).toHaveLength(1));
  });
});

describe("input refused while the page is being captured", () => {
  const refuseClicks = (engine: Engine, detail: string, code: string) =>
    engine.setInputReply((body) =>
      body.kind === "click"
        ? HttpResponse.json({ detail, code }, { status: 409 })
        : HttpResponse.json(
            {
              ok: true,
              runtime_id: body.runtime_id,
              tab_id: body.tab_id,
              input_delivery: "sent",
              input: health(engine.inputs.length),
            },
            { status: 202 },
          ),
    );

  it("shows a short hint for capture_pending without an alert and without resetting the frame topic", async () => {
    const engine = engineDouble();
    mount(engine);
    await firstFrame(engine);
    const controlsBefore = engine.bus.controls.length;
    refuseClicks(engine, CAPTURE_PENDING, "capture_pending");
    act(() => {
      void view().sendInput(click(view().frame?.spatial_revision));
    });
    await waitFor(() => expect(engine.inputs).toHaveLength(1));
    await waitFor(() => expect(view().inputHint).toBe(CAPTURE_PENDING_HINT));
    expect(view().error).toBeUndefined();
    await sleep(600);
    expect(engine.bus.opens).toHaveLength(1);
    expect(engine.bus.has(FRAME_KEY)).toBe(true);
    expect(engine.bus.controls).toHaveLength(controlsBefore);
    expect(view().error).toBeUndefined();
    expect(view().frameInputEnabled).toBe(true);
    await waitFor(() => expect(view().inputHint).toBeUndefined(), {
      timeout: 4000,
    });
    expect(view().error).toBeUndefined();
  }, 10_000);

  it("matches capture_pending on its code, never on the message text", async () => {
    const engine = engineDouble();
    mount(engine);
    await firstFrame(engine);
    refuseClicks(engine, CAPTURE_PENDING, "something_else");
    act(() => {
      void view().sendInput(click(view().frame?.spatial_revision));
    });
    await waitFor(() => expect(view().error).toBe(CAPTURE_PENDING));
    expect(view().inputHint).toBeUndefined();
  });

  it("keeps the input queued behind a refused click", async () => {
    const engine = engineDouble();
    mount(engine);
    await firstFrame(engine);
    const controlsBefore = engine.bus.controls.length;
    refuseClicks(engine, CAPTURE_PENDING, "capture_pending");
    act(() => {
      void view().sendInput(click(view().frame?.spatial_revision));
      void view().sendInput(key("Enter"));
    });
    await waitFor(() => expect(engine.inputs).toHaveLength(2));
    expect(engine.inputs.map((input) => input.kind)).toEqual(["click", "key"]);
    expect(view().error).toBeUndefined();
    expect(engine.bus.opens).toHaveLength(1);
    expect(engine.bus.has(FRAME_KEY)).toBe(true);
    expect(engine.bus.controls).toHaveLength(controlsBefore);
  });

  it("keeps a distinct persistent error for capture_unresolved", async () => {
    const engine = engineDouble();
    mount(engine);
    await firstFrame(engine);
    refuseClicks(engine, CAPTURE_UNRESOLVED, "capture_unresolved");
    act(() => {
      void view().sendInput(click(view().frame?.spatial_revision));
    });
    await waitFor(() => expect(view().error).toBe(CAPTURE_UNRESOLVED));
    expect(view().inputHint).toBeUndefined();
    await sleep(3000);
    expect(view().error).toBe(CAPTURE_UNRESOLVED);
    expect(view().inputHint).toBeUndefined();
  }, 10_000);
});

describe("pane ownership: passive hand-over by owner epoch", () => {
  const delayed = (engine: Engine, epoch: number) =>
    engine.publish({
      owner_epoch: epoch,
      viewport: OUR_PANE,
      spatial_revision: `delayed-${epoch}`,
    });

  it("becomes interactive without a click when the other view leaves and the engine re-elects this one", async () => {
    const engine = engineDouble();
    engine.grantTo("other-view", OLD_OWNER);
    mount(engine);
    await waitForFrameInterest(engine);
    engine.publish();
    await waitFor(() => expect(view().frame?.display).toBe("other_view"));
    act(() => {
      void view().sendInput(key("Enter"));
    });
    await sleep(100);
    expect(engine.inputs).toEqual([]);

    const controlsBefore = engine.bus.controls.length;
    engine.leave("other-view");
    engine.publish();
    await waitFor(() => expect(view().frame?.display).toBeUndefined());
    await waitFor(() => expect(view().frameInputEnabled).toBe(true));
    act(() => {
      void view().sendInput(click(view().frame?.spatial_revision));
      void view().sendInput(key("Enter"));
    });
    await waitFor(() =>
      expect(engine.inputs).toEqual([
        expect.objectContaining({ kind: "click", x: 400, y: 200 }),
        expect.objectContaining({ kind: "key", key: "Enter" }),
      ]),
    );
    expect(claims(engine)).toEqual([]);
    expect(engine.bus.has(FRAME_KEY)).toBe(true);
    expect(engine.bus.controls).toHaveLength(controlsBefore);
  });

  it("stays display-only after the other view leaves when the engine sends no owner epochs", async () => {
    const engine = engineDouble({ epochs: false });
    engine.grantTo("other-view", OLD_OWNER);
    mount(engine);
    await waitForFrameInterest(engine);
    engine.publish();
    await waitFor(() => expect(view().frame?.display).toBe("other_view"));
    engine.leave("other-view");
    engine.publish();
    await sleep(150);
    engine.publish();
    await sleep(150);
    expect(view().frame?.display).toBe("other_view");
    act(() => {
      void view().sendInput(key("Enter"));
    });
    await sleep(200);
    expect(engine.inputs).toEqual([]);
  });

  it("does not promote on a delayed positive frame whose epoch is not newer than the last denial", async () => {
    const engine = engineDouble();
    mount(engine);
    await firstFrame(engine);
    engine.setResizeReply((body) =>
      body.claim
        ? undefined
        : HttpResponse.json({
            applied: false,
            reason: "pane_owned_by_another_viewer",
            owner_epoch: 6,
          }),
    );
    resizeWindowTo({ width: OUR_PANE.width, height: OUR_PANE.height });
    await waitFor(() => expect(engine.resizes).toHaveLength(2));
    await waitFor(() => expect(view().frame?.display).toBe("other_view"));

    for (const epoch of [5, 6]) {
      delayed(engine, epoch);
      await waitFor(() =>
        expect(view().frame?.spatial_revision).toBe(`delayed-${epoch}`),
      );
      expect(view().frame?.display).toBe("other_view");
      act(() => {
        void view().sendInput(key("Enter"));
      });
      await sleep(150);
      expect(engine.inputs).toEqual([]);
    }
    expect(claims(engine)).toEqual([]);

    delayed(engine, 7);
    await waitFor(() =>
      expect(view().frame?.spatial_revision).toBe("delayed-7"),
    );
    await waitFor(() => expect(view().frame?.display).toBeUndefined());
    act(() => {
      void view().sendInput(key("Enter"));
    });
    await waitFor(() =>
      expect(engine.inputs).toEqual([
        expect.objectContaining({ kind: "key", key: "Enter" }),
      ]),
    );
  });

  it("does not promote when a newer denial arrives before the qualifying frame is presented", async () => {
    const engine = engineDouble();
    const { store } = mount(engine);
    await firstFrame(engine);
    observeFrameReceipts(engine, store);
    engine.setResizeReply((body) =>
      body.claim
        ? undefined
        : HttpResponse.json({
            applied: false,
            reason: "pane_owned_by_another_viewer",
            owner_epoch: 6,
          }),
    );
    resizeWindowTo({ width: OUR_PANE.width, height: OUR_PANE.height });
    await waitFor(() => expect(view().frame?.display).toBe("other_view"));

    let finishDecode: () => void = () => undefined;
    decoder.decode.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          finishDecode = resolve;
        }),
    );
    let finishDenial: () => void = () => undefined;
    decoder.decode.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          finishDenial = resolve;
        }),
    );
    const decodes = decoder.decode.mock.calls.length;
    const receipts = engine.received.length;
    const frameBefore = view().frame?.spatial_revision;
    delayed(engine, 8);
    await waitFor(() =>
      expect(decoder.decode).toHaveBeenCalledTimes(decodes + 1),
    );
    engine.publish({
      owner_viewer_id: "other-view",
      owner_epoch: 9,
      spatial_revision: "denied-9",
    });
    await waitFor(() => expect(engine.received).toHaveLength(receipts + 2));
    act(() => finishDecode());
    await waitFor(() =>
      expect(decoder.decode).toHaveBeenCalledTimes(decodes + 2),
    );
    expect(view().frame?.spatial_revision).toBe(frameBefore);
    expect(view().frame?.display).toBe("other_view");
    act(() => finishDenial());
    await waitFor(() =>
      expect(view().frame?.spatial_revision).toBe("denied-9"),
    );
    expect(view().frame?.display).toBe("other_view");
    act(() => {
      void view().sendInput(key("Enter"));
    });
    await sleep(200);
    expect(engine.inputs).toEqual([]);
  });

  it("keeps ownership when a delayed denial older than the epoch in force arrives", async () => {
    const engine = engineDouble();
    mount(engine);
    await firstFrame(engine);
    engine.publish({ owner_epoch: 3, spatial_revision: "owned-3" });
    await waitFor(() => expect(view().frame?.spatial_revision).toBe("owned-3"));
    engine.setResizeReply(() =>
      HttpResponse.json({
        applied: false,
        reason: "pane_owned_by_another_viewer",
        owner_epoch: 2,
      }),
    );
    resizeWindowTo({ width: OUR_PANE.width, height: OUR_PANE.height });
    await waitFor(() => expect(engine.resizes).toHaveLength(2));
    await sleep(150);
    expect(view().frame?.display).toBeUndefined();
    act(() => {
      void view().sendInput(key("Enter"));
    });
    await waitFor(() =>
      expect(engine.inputs).toEqual([
        expect.objectContaining({ kind: "key", key: "Enter" }),
      ]),
    );
  });
});

const lastFulfilledResize = (store: AppStore) =>
  Object.values(store.getState().browserApi.mutations).find(
    (entry) =>
      entry?.endpointName === "projectBrowserResize" &&
      entry.status === QueryStatus.fulfilled,
  )?.requestId;

const waitForNewResize = (store: AppStore, previous: string | undefined) =>
  waitFor(() => {
    const fulfilled = lastFulfilledResize(store);
    expect(fulfilled).toBeDefined();
    expect(fulfilled).not.toBe(previous);
  });

const drainMicrotasks = async (done: () => boolean) => {
  for (let turn = 0; turn < 500; turn += 1) {
    if (done()) return true;
    await Promise.resolve();
  }
  return done();
};

async function statusThenResizeBeforeRender(
  engine: Engine,
  store: AppStore,
  answer: Record<string, unknown>,
) {
  const releaseResize = engine.holdResizes();
  const resizesBefore = engine.resizes.length;
  resizeWindowTo({ width: 700, height: 400 });
  await waitFor(() => expect(engine.resizes).toHaveLength(resizesBefore + 1));
  const fulfilledBefore = lastFulfilledResize(store);
  const before = selectBrowserStatusProjection(store.getState())?.frame;
  const renderedBefore = renderedNotices.length;
  await act(async () => {
    engine.setStatus(answer);
    expect(
      await drainMicrotasks(
        () => selectBrowserStatusProjection(store.getState())?.frame !== before,
      ),
    ).toBe(true);
    expect(renderedNotices).toHaveLength(renderedBefore);
    releaseResize();
    expect(
      await drainMicrotasks(() => {
        const fulfilled = lastFulfilledResize(store);
        return fulfilled !== undefined && fulfilled !== fulfilledBefore;
      }),
    ).toBe(true);
    expect(renderedNotices).toHaveLength(renderedBefore);
  });
}

describe("tool viewport indicator: arrival order across status pushes and resize answers", () => {
  it("shows the override when a resize answer lands after a status that React has not rendered yet", async () => {
    const engine = engineDouble();
    const { store } = mount(engine);
    await firstFrame(engine);
    engine.setOverrideActive(true);
    await statusThenResizeBeforeRender(engine, store, statusWith(false));
    expect(view().toolViewportNotice).toBe(TOOL_VIEWPORT);
  });

  it("follows a tool viewport instead of re-asserting the pane after such a late resize answer", async () => {
    const engine = engineDouble();
    const { store } = mount(engine);
    await firstFrame(engine);
    engine.setOverrideActive(true);
    await statusThenResizeBeforeRender(engine, store, statusWith(false));
    const resizesBefore = engine.resizes.length;
    engine.publish({ viewport: TOOL, spatial_revision: "tool-after" });
    await sleep(150);
    expect(engine.resizes).toHaveLength(resizesBefore);
    await waitFor(() =>
      expect(view().frame?.spatial_revision).toBe("tool-after"),
    );
    expect(view().frame?.display).toBeUndefined();
    expect(view().spatialInputEnabled).toBe(true);
  });

  it("hides the override when a status that reports it is followed by a resize answer that does not", async () => {
    const engine = engineDouble();
    engine.setStatus(statusWith(true));
    engine.setOverrideActive(true);
    const { store } = mount(engine);
    await firstFrame(engine);
    await waitFor(() => expect(view().toolViewportNotice).toBe(TOOL_VIEWPORT));
    engine.setOverrideActive(false);
    await statusThenResizeBeforeRender(engine, store, statusWith(true));
    expect(view().toolViewportNotice).toBeUndefined();
  });

  it("keeps the observation of a fresh status while the engine next reports busy", async () => {
    const engine = engineDouble();
    const { store } = mount(engine);
    await firstFrame(engine);
    engine.setStatus(statusWith(true));
    await waitFor(() => expect(view().toolViewportNotice).toBe(TOOL_VIEWPORT));
    engine.setStatus(statusWith(false, { busy: true }));
    await waitFor(() =>
      expect(selectProjectBrowserStatus(store.getState())?.busy).toBe(true),
    );
    expect(view().toolViewportNotice).toBe(TOOL_VIEWPORT);
    engine.setStatus(statusWith(false));
    await waitFor(() => expect(view().toolViewportNotice).toBeUndefined());
  });
});

describe("tool viewport indicator: only fresh evidence for this runtime and tab counts", () => {
  it.each([
    ["its own pane", false],
    ["a pane owned by another view", true],
  ] as const)(
    "never shows the flag of a busy snapshot on mount with %s",
    async (_name, foreign) => {
      const engine = engineDouble();
      if (foreign) engine.grantTo("other-view", OLD_OWNER);
      engine.setStatus(statusWith(true, { busy: true }));
      mount(engine);
      await waitForFrameInterest(engine);
      engine.publish();
      await waitFor(() => expect(view().frame).toBeDefined());
      await sleep(150);
      expect(view().toolViewportNotice).toBeUndefined();
      expect(renderedNotices).not.toContain(TOOL_VIEWPORT);
    },
  );

  it("shows the flag of a fresh status that the engine has not contradicted", async () => {
    const engine = engineDouble();
    engine.setStatus(statusWith(true));
    engine.setOverrideActive(true);
    mount(engine);
    await firstFrame(engine);
    await waitFor(() => expect(view().toolViewportNotice).toBe(TOOL_VIEWPORT));
  });

  it("starts a switched runtime without the previous override and never shows the flag of its busy snapshot", async () => {
    const engine = engineDouble();
    engine.setOverrideActive(true);
    engine.setStatus(statusWith(true));
    mount(engine);
    await firstFrame(engine);
    await waitFor(() => expect(view().toolViewportNotice).toBe(TOOL_VIEWPORT));
    engine.setOverrideActive(false);
    engine.setStatus({
      ...statusWith(true, { busy: true }),
      runtime_id: "runtime-b",
    });
    const before = renderedNotices.length;
    await waitFor(() => expect(view().runtimeId).toBe("runtime-b"));
    await sleep(150);
    expect(view().toolViewportNotice).toBeUndefined();
    expect(renderedNotices.slice(before)).not.toContain(TOOL_VIEWPORT);
  });

  it("does not carry the override of one tab over to another tab of the same runtime", async () => {
    const engine = engineDouble();
    engine.setOverrideActive(true, TAB);
    engine.setStatus(statusWith(true));
    const mounted = mount(engine);
    await firstFrame(engine);
    await waitFor(() => expect(view().toolViewportNotice).toBe(TOOL_VIEWPORT));
    const before = renderedNotices.length;
    mounted.rerender(<Harness tabId="tab-a" />);
    await waitFor(() =>
      expect(engine.resizes[engine.resizes.length - 1].tab_id).toBe("tab-a"),
    );
    await sleep(150);
    expect(view().toolViewportNotice).toBeUndefined();
    expect(renderedNotices.slice(before)).not.toContain(TOOL_VIEWPORT);
  });
});

describe("pane ownership: ordinary positive resize answers", () => {
  it("keeps ownership when an applied answer already advanced the epoch past a buffered denial", async () => {
    const engine = engineDouble();
    const { store } = mount(engine);
    await firstFrame(engine);
    const controlsBefore = engine.bus.controls.length;
    const resizeBefore = lastFulfilledResize(store);
    engine.setResizeReply(() =>
      HttpResponse.json({ applied: true, reason: null, owner_epoch: 8 }),
    );
    resizeWindowTo({ width: 700, height: 400 });
    await waitFor(() => expect(engine.resizes).toHaveLength(2));
    await waitForNewResize(store, resizeBefore);
    expect(engine.bus.has(FRAME_KEY)).toBe(true);
    expect(engine.bus.controls).toHaveLength(controlsBefore);
    observeFrameReceipts(engine, store);
    const receipts = engine.received.length;
    engine.publish({ owner_viewer_id: "other-view", owner_epoch: 7 });
    await waitFor(() => expect(engine.received).toHaveLength(receipts + 1));
    await sleep(100);
    expect(view().frame?.display).toBeUndefined();
    act(() => {
      void view().sendInput(key("Enter"));
    });
    await waitFor(() =>
      expect(engine.inputs).toEqual([
        expect.objectContaining({ kind: "key", key: "Enter" }),
      ]),
    );
  });

  it("still gives the pane up to a denial of a newer epoch than the applied answer", async () => {
    const engine = engineDouble();
    const { store } = mount(engine);
    await firstFrame(engine);
    const controlsBefore = engine.bus.controls.length;
    const resizeBefore = lastFulfilledResize(store);
    engine.setResizeReply(() =>
      HttpResponse.json({ applied: true, reason: null, owner_epoch: 8 }),
    );
    resizeWindowTo({ width: 700, height: 400 });
    await waitForNewResize(store, resizeBefore);
    expect(engine.bus.has(FRAME_KEY)).toBe(true);
    expect(engine.bus.controls).toHaveLength(controlsBefore);
    await sleep(100);
    engine.publish({ owner_viewer_id: "other-view", owner_epoch: 9 });
    await waitFor(() => expect(view().frame?.display).toBe("other_view"));
  });
});

describe("pane ownership: a frame presented after the evidence moved on", () => {
  const RESIZING = "Resizing the browser pane…";
  const SAME_CAP = { width: 800, height: 300, device_scale_factor: 1 };

  const holdDecode = () => {
    let release: () => void = () => undefined;
    decoder.decode.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          release = resolve;
        }),
    );
    return () => release();
  };
  const pressEnter = () =>
    act(() => {
      void view().sendInput(key("Enter"));
    });
  const deniedAt = async (engine: Engine, epoch: number) => {
    engine.publish({
      owner_viewer_id: "other-view",
      owner_epoch: epoch,
      spatial_revision: `denied-${epoch}`,
    });
    await waitFor(() =>
      expect(view().frame?.spatial_revision).toBe(`denied-${epoch}`),
    );
    expect(view().frame?.display).toBe("other_view");
  };

  it("does not hand the pane over with a frame older than a buffered denial that an applied resize answer had made stale", async () => {
    const engine = engineDouble();
    const { store } = mount(engine);
    await firstFrame(engine);
    observeFrameReceipts(engine, store);
    await deniedAt(engine, 5);

    const releaseResize = engine.holdResizes();
    engine.setResizeReply(() =>
      HttpResponse.json({ applied: true, reason: null, owner_epoch: 10 }),
    );
    resizeWindowTo(SAME_CAP);
    await waitFor(() => expect(engine.resizes).toHaveLength(2));
    expect(view().notice).toBe(RESIZING);

    const finishFrame = holdDecode();
    const finishDenial = holdDecode();
    const decodes = decoder.decode.mock.calls.length;
    const receipts = engine.received.length;
    engine.publish({
      owner_epoch: 8,
      viewport: SAME_CAP,
      spatial_revision: "frame-8",
    });
    await waitFor(() =>
      expect(decoder.decode).toHaveBeenCalledTimes(decodes + 1),
    );
    releaseResize();
    await waitFor(() => expect(view().notice).not.toBe(RESIZING));
    engine.publish({
      owner_viewer_id: "other-view",
      owner_epoch: 9,
      spatial_revision: "denied-9",
    });
    await waitFor(() => expect(engine.received).toHaveLength(receipts + 2));
    act(() => finishFrame());
    await waitFor(() =>
      expect(decoder.decode).toHaveBeenCalledTimes(decodes + 2),
    );
    expect(view().frame?.spatial_revision).toBe("denied-5");
    expect(view().frame?.display).toBe("other_view");
    pressEnter();
    await sleep(200);
    expect(engine.inputs).toEqual([]);

    act(() => finishDenial());
    await waitFor(() =>
      expect(view().frame?.spatial_revision).toBe("denied-9"),
    );
    expect(view().frame?.display).toBe("other_view");
    engine.publish({
      owner_epoch: 10,
      viewport: SAME_CAP,
      spatial_revision: "frame-10",
    });
    await waitFor(() =>
      expect(view().frame?.spatial_revision).toBe("frame-10"),
    );
    await waitFor(() => expect(view().frame?.display).toBeUndefined());
    pressEnter();
    await waitFor(() =>
      expect(engine.inputs).toEqual([
        expect.objectContaining({ kind: "key", key: "Enter" }),
      ]),
    );
    expect(claims(engine)).toEqual([]);
  });

  it("does not hand the pane over when the agent releases its viewport while the qualifying frame is decoding", async () => {
    const engine = engineDouble();
    engine.setOverrideActive(true);
    engine.setStatus(statusWith(true));
    mount(engine);
    await firstFrame(engine);
    await waitFor(() => expect(view().toolViewportNotice).toBe(TOOL_VIEWPORT));
    await deniedAt(engine, 5);

    const finishTool = holdDecode();
    const decodes = decoder.decode.mock.calls.length;
    engine.publish({
      owner_epoch: 6,
      viewport: TOOL,
      spatial_revision: "tool-6",
    });
    await waitFor(() =>
      expect(decoder.decode).toHaveBeenCalledTimes(decodes + 1),
    );
    engine.setOverrideActive(false);
    engine.setStatus(statusWith(false));
    await waitFor(() => expect(view().toolViewportNotice).toBeUndefined());
    act(() => finishTool());
    await waitFor(() => expect(view().frame?.spatial_revision).toBe("tool-6"));
    expect(view().frame?.display).toBe("other_view");
    pressEnter();
    await sleep(200);
    expect(engine.inputs).toEqual([]);

    engine.publish({
      owner_epoch: 6,
      spatial_revision: "restored-6",
    });
    await waitFor(() =>
      expect(view().frame?.spatial_revision).toBe("restored-6"),
    );
    await waitFor(() => expect(view().frame?.display).toBeUndefined());
    pressEnter();
    await waitFor(() =>
      expect(engine.inputs).toEqual([
        expect.objectContaining({ kind: "key", key: "Enter" }),
      ]),
    );
    expect(claims(engine)).toEqual([]);
  });

  it("does not hand the pane over when a same-cap resize lands while the qualifying frame is decoding", async () => {
    const engine = engineDouble();
    mount(engine);
    await firstFrame(engine);
    await deniedAt(engine, 5);

    const finishOld = holdDecode();
    const decodes = decoder.decode.mock.calls.length;
    engine.publish({
      owner_epoch: 6,
      spatial_revision: "old-geometry",
    });
    await waitFor(() =>
      expect(decoder.decode).toHaveBeenCalledTimes(decodes + 1),
    );
    engine.setResizeReply(() =>
      HttpResponse.json({ applied: true, reason: null, owner_epoch: 6 }),
    );
    resizeWindowTo(SAME_CAP);
    await waitFor(() => expect(engine.resizes).toHaveLength(2));
    await waitFor(() => expect(view().notice).not.toBe(RESIZING));
    act(() => finishOld());
    await waitFor(() =>
      expect(view().frame?.spatial_revision).toBe("old-geometry"),
    );
    expect(view().frame?.display).toBe("other_view");
    pressEnter();
    await sleep(200);
    expect(engine.inputs).toEqual([]);

    engine.publish({
      owner_epoch: 6,
      viewport: SAME_CAP,
      spatial_revision: "new-geometry",
    });
    await waitFor(() =>
      expect(view().frame?.spatial_revision).toBe("new-geometry"),
    );
    await waitFor(() => expect(view().frame?.display).toBeUndefined());
    pressEnter();
    await waitFor(() =>
      expect(engine.inputs).toEqual([
        expect.objectContaining({ kind: "key", key: "Enter" }),
      ]),
    );
    expect(claims(engine)).toEqual([]);
  });
});
