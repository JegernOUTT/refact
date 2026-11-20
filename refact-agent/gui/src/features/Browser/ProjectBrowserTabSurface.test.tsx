import { http, HttpResponse } from "msw";
import { QueryStatus } from "@reduxjs/toolkit/query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  frameStreamRecord,
  frameRecord,
  frameStreamResponse,
  mockFrameDecoder,
} from "./frameStreamTestUtils";
import { FRAME_STREAM_MIME } from "../../services/refact/projectBrowserStream";
import { server } from "../../utils/mockServer";
import {
  createDefaultChatState,
  fireEvent,
  render,
  screen,
  waitFor,
} from "../../utils/test-utils";
import { browserApi } from "../../services/refact/browser";
import { applyChatEvent } from "../Chat/Thread/actions";
import { useProjectBrowserAutoOpen } from "../Workspace/useProjectBrowserAutoOpen";
import {
  openTab,
  selectBrowserViewOwners,
  showBrowserTabForChat,
} from "../Workspace/workspaceSlice";
import { framePosition } from "./projectBrowserFrame";
import { PaneSurfaceActivityProvider } from "../Workspace/PaneHeaderContext";
import { ProjectBrowserTabSurface } from "./ProjectBrowserTabSurface";
import {
  selectBrowserTabAwaitingStatus,
  selectProjectBrowserStatus,
} from "./browserViews";
import { BrowserToggleButton } from "../../components/Buttons/BrowserToggleButton";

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
  viewport: { width: 1200, height: 600 },
  url: "https://example.test/b",
  title: "Example B",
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

const originalVisibility = Object.getOwnPropertyDescriptor(
  document,
  "visibilityState",
);
let decoder: ReturnType<typeof mockFrameDecoder>;
let migrationRequests = 0;
let legacyFrameRequests = 0;

beforeEach(() => {
  decoder = mockFrameDecoder();
  migrationRequests = 0;
  legacyFrameRequests = 0;
  server.use(
    http.post("*/v1/browser/project/frame", () => {
      legacyFrameRequests += 1;
      return HttpResponse.json(
        { detail: "unexpected legacy polling" },
        { status: 500 },
      );
    }),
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
  expect(legacyFrameRequests).toBe(0);
  Reflect.deleteProperty(HTMLElement.prototype, "clientWidth");
  Reflect.deleteProperty(HTMLElement.prototype, "clientHeight");
  if (originalVisibility)
    Object.defineProperty(document, "visibilityState", originalVisibility);
  else Reflect.deleteProperty(document, "visibilityState");
  vi.restoreAllMocks();
});

describe("Project browser tab surface", () => {
  it("maps displayed screenshot pixels to CSS viewport coordinates and rejects letterboxing", () => {
    const bounds = { left: 10, top: 20, width: 300, height: 200 };
    expect(framePosition(frame, bounds, 160, 120)).toEqual({ x: 600, y: 300 });
    expect(framePosition(frame, bounds, 160, 25)).toBeNull();
  });

  it("requests frames and resizes for its own tab, not the tool's active tab", async () => {
    const frames: unknown[] = [];
    const resizes: unknown[] = [];
    server.use(
      http.post("*/v1/browser/project/status", () =>
        HttpResponse.json(liveStatus),
      ),
      http.post(
        "*/v1/browser/project/frames/subscribe",
        async ({ request }) => {
          frames.push(await request.json());
          return frameStreamResponse();
        },
      ),
      http.post("*/v1/browser/project/resize", async ({ request }) => {
        resizes.push(await request.json());
        return HttpResponse.json({ applied: true });
      }),
    );
    render(<ProjectBrowserTabSurface tabId="tab-b" />);
    await screen.findByRole("img", { name: "Browser page" });
    expect(frames).toEqual([
      { runtime_id: "runtime-a", tab_id: "tab-b", max_side: 800 },
    ]);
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
    server.use(
      http.post("*/v1/browser/project/status", () =>
        HttpResponse.json(liveStatus),
      ),
      http.post("*/v1/browser/project/frames/subscribe", () =>
        frameStreamResponse(),
      ),
      http.post("*/v1/browser/project/resize", () =>
        HttpResponse.json({ applied: true }),
      ),
      http.post("*/v1/browser/project/input", async ({ request }) => {
        inputs.push(await request.json());
        return HttpResponse.json({ ok: true });
      }),
    );
    render(<ProjectBrowserTabSurface tabId="tab-b" />);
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
    controlledStreams();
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
    render(<ProjectBrowserTabSurface tabId="tab-b" />);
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
    server.use(
      http.post("*/v1/browser/project/status", () =>
        HttpResponse.json(liveStatus),
      ),
      http.post("*/v1/browser/project/frames/subscribe", () =>
        frameStreamResponse(),
      ),
      http.post("*/v1/browser/project/resize", () =>
        HttpResponse.json({ applied: true }),
      ),
      http.post("*/v1/browser/project/navigate", async ({ request }) => {
        navigations.push(await request.json());
        return HttpResponse.json(liveStatus);
      }),
    );
    render(<ProjectBrowserTabSurface tabId="tab-b" />);
    fireEvent.click(await screen.findByRole("button", { name: "Reload" }));
    await waitFor(() =>
      expect(navigations).toEqual([{ op: "reload", tab_id: "tab-b" }]),
    );
  });

  it("shows a closed state when the Chromium tab is gone, without any migration UI", async () => {
    server.use(
      http.post("*/v1/browser/project/status", () =>
        HttpResponse.json({ ...liveStatus, tabs: [liveStatus.tabs[0]] }),
      ),
    );
    render(<ProjectBrowserTabSurface tabId="tab-b" />);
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
    server.use(
      http.post("*/v1/browser/project/status", () =>
        HttpResponse.json(liveStatus),
      ),
      http.post("*/v1/browser/project/resize", () =>
        HttpResponse.json({ applied: true }),
      ),
      http.post("*/v1/browser/project/frames/subscribe", () =>
        HttpResponse.json({ detail: "unknown tab" }, { status: 410 }),
      ),
    );
    render(<ProjectBrowserTabSurface tabId="tab-b" />);
    expect(
      await screen.findByRole("heading", {
        name: "This browser tab is closed",
      }),
    ).toBeInTheDocument();
  });

  it("shows a closed tab and never starts the browser when it is not running", async () => {
    let starts = 0;
    let statuses = 0;
    server.use(
      http.post("*/v1/browser/project/status", () => {
        statuses += 1;
        return HttpResponse.json({
          project_id: "test-project",
          running: false,
          connected: false,
          tabs: [],
        });
      }),
      http.post("*/v1/browser/project/start", () => {
        starts += 1;
        return HttpResponse.json({ ...liveStatus, launched: true });
      }),
    );
    render(<ProjectBrowserTabSurface tabId="tab-b" />);
    expect(
      await screen.findByRole("heading", {
        name: "This browser tab is closed",
      }),
    ).toBeInTheDocument();
    expect(screen.getByText(/Browser rail/)).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Start browser" }),
    ).not.toBeInTheDocument();
    await waitFor(() => expect(statuses).toBeGreaterThanOrEqual(1));
    await new Promise((resolve) => setTimeout(resolve, 100));
    expect(starts).toBe(0);
    expect(migrationRequests).toBe(0);
  });

  it("keeps the last frame and retries when the engine answers 409", async () => {
    let frames = 0;
    server.use(
      http.post("*/v1/browser/project/status", () =>
        HttpResponse.json(liveStatus),
      ),
      http.post("*/v1/browser/project/resize", () =>
        HttpResponse.json({ applied: true }),
      ),
      http.post("*/v1/browser/project/frames/subscribe", () => {
        frames += 1;
        return frames === 1
          ? new HttpResponse(frameRecord().buffer, {
              headers: { "Content-Type": FRAME_STREAM_MIME },
            })
          : HttpResponse.json(
              {
                detail:
                  "the project browser is busy with another operation; try again",
              },
              { status: 409 },
            );
      }),
    );
    render(<ProjectBrowserTabSurface tabId="tab-b" />);
    await screen.findByRole("img", { name: "Browser page" });
    await waitFor(() => expect(frames).toBeGreaterThanOrEqual(3), {
      timeout: 4000,
    });
    expect(screen.getByRole("img", { name: "Browser page" })).toBeVisible();
    expect(
      screen.queryByRole("heading", { name: "This browser tab is closed" }),
    ).not.toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("does not treat a busy status without tabs as a closed tab", async () => {
    let statuses = 0;
    server.use(
      http.post("*/v1/browser/project/status", () => {
        statuses += 1;
        return HttpResponse.json({ ...liveStatus, busy: true, tabs: [] });
      }),
    );
    render(<ProjectBrowserTabSurface tabId="tab-b" />);
    expect(
      await screen.findByText("Waiting for a browser frame…"),
    ).toBeInTheDocument();
    await waitFor(() => expect(statuses).toBeGreaterThanOrEqual(1));
    expect(
      screen.queryByRole("heading", { name: "This browser tab is closed" }),
    ).not.toBeInTheDocument();
  });

  it("only subscribes for active panes", async () => {
    const requested: string[] = [];
    server.use(
      http.post("*/v1/browser/project/status", () =>
        HttpResponse.json(liveStatus),
      ),
      http.post("*/v1/browser/project/resize", () =>
        HttpResponse.json({ applied: true }),
      ),
      http.post(
        "*/v1/browser/project/frames/subscribe",
        async ({ request }) => {
          const body = (await request.json()) as { tab_id: string };
          requested.push(body.tab_id);
          return frameStreamResponse({ tab_id: body.tab_id });
        },
      ),
    );
    render(
      <>
        <PaneSurfaceActivityProvider active>
          <ProjectBrowserTabSurface tabId="tab-a" />
        </PaneSurfaceActivityProvider>
        <PaneSurfaceActivityProvider active={false}>
          <ProjectBrowserTabSurface tabId="tab-b" />
        </PaneSurfaceActivityProvider>
      </>,
    );
    await screen.findByRole("img", { name: "Browser page" });
    expect(requested).toEqual(["tab-a"]);
    expect(requested).not.toContain("tab-b");
  });
});

function controlledStreams() {
  let runtimeId = "runtime-a";
  const subscriptions: {
    signal: AbortSignal;
    write: (record: Uint8Array) => void;
    runtimeId: string;
  }[] = [];
  const resizes: unknown[] = [];
  server.use(
    http.post("*/v1/browser/project/status", () =>
      HttpResponse.json({ ...liveStatus, runtime_id: runtimeId }),
    ),
    http.post("*/v1/browser/project/resize", async ({ request }) => {
      resizes.push(await request.json());
      return HttpResponse.json({ applied: true });
    }),
    http.post("*/v1/browser/project/frames/subscribe", async ({ request }) => {
      const body = (await request.json()) as { runtime_id: string };
      return new HttpResponse(
        new ReadableStream<Uint8Array>({
          start(controller) {
            subscriptions.push({
              signal: request.signal,
              runtimeId: body.runtime_id,
              write: (record) => controller.enqueue(record),
            });
          },
        }),
        { headers: { "Content-Type": FRAME_STREAM_MIME } },
      );
    }),
  );
  return {
    subscriptions,
    resizes,
    restart: () => {
      runtimeId = "runtime-b";
    },
  };
}

const paneView = (active: boolean) => (
  <PaneSurfaceActivityProvider active={active}>
    <ProjectBrowserTabSurface tabId="tab-b" />
  </PaneSurfaceActivityProvider>
);

function inputGate() {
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
      return HttpResponse.json({ ok: true });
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
  vi.spyOn(image, "getBoundingClientRect").mockReturnValue(
    new DOMRect(0, 0, 800, 400),
  );
  fireEvent.click(image, { clientX: 400, clientY: 200 });
};

describe("Project browser live frame lifetime", () => {
  it.each(["deactivate", "hide"])(
    "drops unsent input on %s and fences same-size resume until decode",
    async (action) => {
      const { subscriptions } = controlledStreams();
      const gate = inputGate();
      const { rerender } = render(paneView(true));
      await waitFor(() => expect(subscriptions).toHaveLength(1));
      subscriptions[0].write(frameRecord({ spatial_revision: "first" }));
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
          fireEvent(document, new Event("visibilitychange"));
        }
      };
      activate(false);
      expect(sinkByName()).toBeDisabled();
      activate(true);
      await waitFor(() => expect(subscriptions).toHaveLength(2));
      expect(sinkByName()).toBeDisabled();
      clickInFrame();
      let decode: () => void = () => undefined;
      decoder.decode.mockImplementationOnce(
        () =>
          new Promise<void>((r) => {
            decode = r;
          }),
      );
      subscriptions[1].write(frameRecord({ spatial_revision: "resumed" }));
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

  it("keeps routing to the displayed JPEG while its replacement is decoding", async () => {
    const { subscriptions } = controlledStreams();
    const gate = inputGate();
    gate.release();
    render(paneView(true));
    await waitFor(() => expect(subscriptions).toHaveLength(1));
    subscriptions[0].write(frameRecord({ spatial_revision: "displayed" }));
    const image = await screen.findByRole("img", { name: "Browser page" });
    let decode: () => void = () => undefined;
    decoder.decode.mockImplementationOnce(
      () =>
        new Promise<void>((r) => {
          decode = r;
        }),
    );
    subscriptions[0].write(frameRecord({ spatial_revision: "next" }));
    await waitFor(() => expect(decoder.decode).toHaveBeenCalledTimes(2));
    clickInFrame();
    await waitFor(() => expect(gate.requests).toHaveLength(1));
    decode();
    await waitFor(() => expect(image).not.toBeInTheDocument());
    clickInFrame();
    await waitFor(() => expect(gate.requests).toHaveLength(2));
    expect(gate.requests.map((r) => r.spatial_revision)).toEqual([
      "displayed",
      "next",
    ]);
  });

  it("waits for the old resize on reopen, then only accepts the current viewport", async () => {
    const { subscriptions } = controlledStreams();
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
    const { rerender, unmount } = render(paneView(true));
    await waitFor(() => expect(subscriptions).toHaveLength(1));
    subscriptions[0].write(frameRecord());
    await screen.findByRole("img");
    width = 700;
    fireEvent(window, new Event("resize"));
    await waitFor(() => expect(sizes).toEqual([800, 700]));
    expect(sinkByName()).toBeDisabled();
    clickInFrame();
    rerender(paneView(false));
    unmount();
    width = 600;
    render(paneView(true));
    // Wait for the newly mounted view's first measurement to complete.
    await screen.findByRole("textbox", { name: "Address" });
    expect(subscriptions).toHaveLength(1);
    expect(sizes).toEqual([800, 700]);
    unblock();
    await waitFor(() => expect(subscriptions).toHaveLength(2));
    expect(sizes).toEqual([800, 700, 600]);
    subscriptions[1].write(frameRecord());
    subscriptions[1].write(
      frameStreamRecord({
        type: "error",
        status: 409,
        detail: "stale viewport barrier",
      }),
    );
    await waitFor(() => expect(subscriptions).toHaveLength(3));
    expect(screen.queryByRole("img")).not.toBeInTheDocument();
    subscriptions[2].write(
      frameRecord({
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
    const { subscriptions } = controlledStreams();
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
    render(paneView(true));
    await waitFor(() => expect(subscriptions).toHaveLength(1));
    subscriptions[0].write(
      frameRecord({
        viewport: { width: 640, height: 320, device_scale_factor: 2 },
      }),
    );
    await screen.findByRole("img");
    clickInFrame();
    await waitFor(() => expect(requests).toMatchObject([{ x: 320, y: 160 }]));
  });

  it("refreshes after an uncertain gesture without replaying it or clearing its error", async () => {
    const { subscriptions } = controlledStreams();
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
    render(paneView(true));
    await waitFor(() => expect(subscriptions).toHaveLength(1));
    subscriptions[0].write(frameRecord());
    await screen.findByRole("img");
    clickInFrame();
    clickInFrame();
    await waitFor(() => expect(inputs).toBe(1));
    subscriptions[0].write(frameRecord({ url: "https://example.test/next" }));
    await waitFor(() =>
      expect(screen.getByRole("textbox", { name: "Address" })).toHaveValue(
        "https://example.test/next",
      ),
    );
    release();
    await waitFor(() => expect(subscriptions).toHaveLength(2));
    expect(sinkByName()).toBeDisabled();
    subscriptions[1].write(frameRecord());
    await waitFor(() => expect(sinkByName()).toBeEnabled());
    expect(inputs).toBe(1);
    expect(screen.getByRole("alert")).toHaveTextContent(
      "the input may have been applied",
    );
  });
  it("keeps pixels through navigation and requests one fresh stream after settlement", async () => {
    const { subscriptions, resizes } = controlledStreams();
    let releaseNavigate: () => void = () => undefined;
    const navigationGate = new Promise<void>((resolve) => {
      releaseNavigate = resolve;
    });
    let releaseStatus: () => void = () => undefined;
    let statusGate = Promise.resolve();
    let navigations = 0;
    server.use(
      http.post("*/v1/browser/project/status", async () => {
        await statusGate;
        return HttpResponse.json(liveStatus);
      }),
      http.post("*/v1/browser/project/navigate", async () => {
        navigations += 1;
        await navigationGate;
        return HttpResponse.json({ ...liveStatus, busy: true, tabs: [] });
      }),
    );
    const { store } = render(<ProjectBrowserTabSurface tabId="tab-b" />);
    await waitFor(() => expect(subscriptions).toHaveLength(1));
    subscriptions[0].write(frameRecord());
    const frame = await screen.findByRole("img", { name: "Browser page" });
    await waitFor(() => expect(resizes).toHaveLength(1));

    const reload = screen.getByRole("button", { name: "Reload" });
    statusGate = new Promise<void>((resolve) => {
      releaseStatus = resolve;
    });
    fireEvent.click(reload);
    await waitFor(() => expect(reload).toBeDisabled());
    await waitFor(() => expect(navigations).toBe(1));
    expect(frame).toBeInTheDocument();
    expect(subscriptions).toHaveLength(1);
    expect(subscriptions[0].signal.aborted).toBe(false);

    releaseNavigate();
    await waitFor(() =>
      expect(selectProjectBrowserStatus(store.getState())?.busy).toBe(true),
    );
    await waitFor(() =>
      expect(
        Object.values(store.getState().browserApi.mutations).some(
          (mutation) =>
            mutation?.endpointName === "projectBrowserNavigate" &&
            mutation.status === QueryStatus.fulfilled,
        ),
      ).toBe(true),
    );
    expect(reload).toBeDisabled();
    expect(frame).toBeInTheDocument();
    await waitFor(() => expect(subscriptions).toHaveLength(2));
    expect(subscriptions[0].signal.aborted).toBe(true);
    const refresh = store.dispatch(
      browserApi.endpoints.projectBrowserStatus.initiate(undefined, {
        forceRefetch: true,
        subscribe: false,
      }),
    );
    releaseStatus();
    await refresh;
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Reload" })).toBeEnabled(),
    );
    expect(subscriptions).toHaveLength(2);
    expect(subscriptions[1].signal.aborted).toBe(false);
    expect(resizes).toHaveLength(1);
  });

  it("cancels the open stream on document hide, pane deactivation and unmount", async () => {
    const { subscriptions } = controlledStreams();
    const pane = (active: boolean) => (
      <PaneSurfaceActivityProvider active={active}>
        <ProjectBrowserTabSurface tabId="tab-b" />
      </PaneSurfaceActivityProvider>
    );
    const { rerender, unmount } = render(pane(true));
    await waitFor(() => expect(subscriptions).toHaveLength(1));
    Object.defineProperty(document, "visibilityState", {
      configurable: true,
      value: "hidden",
    });
    fireEvent(document, new Event("visibilitychange"));
    await waitFor(() => expect(subscriptions[0].signal.aborted).toBe(true));
    Object.defineProperty(document, "visibilityState", {
      configurable: true,
      value: "visible",
    });
    fireEvent(document, new Event("visibilitychange"));
    await waitFor(() => expect(subscriptions).toHaveLength(2));
    rerender(pane(false));
    await waitFor(() => expect(subscriptions[1].signal.aborted).toBe(true));
    rerender(pane(true));
    await waitFor(() => expect(subscriptions).toHaveLength(3));
    unmount();
    expect(subscriptions[2].signal.aborted).toBe(true);
    expect(subscriptions).toHaveLength(3);
  });

  it("drops the old runtime's decoded frame and cannot revive a terminally closed tab", async () => {
    const { subscriptions, restart } = controlledStreams();
    const { store } = render(<ProjectBrowserTabSurface tabId="tab-b" />);
    await waitFor(() => expect(subscriptions).toHaveLength(1));
    subscriptions[0].write(frameRecord());
    const src = (
      await screen.findByRole("img", { name: "Browser page" })
    ).getAttribute("src");
    restart();
    await store.dispatch(
      browserApi.endpoints.projectBrowserStatus.initiate(undefined, {
        forceRefetch: true,
        subscribe: false,
      }),
    );
    await waitFor(() => expect(subscriptions).toHaveLength(2));
    expect(subscriptions[0].signal.aborted).toBe(true);
    expect(subscriptions[1].runtimeId).toBe("runtime-b");
    expect(decoder.revoke).toHaveBeenCalledWith(src);
    expect(screen.queryByRole("img")).not.toBeInTheDocument();
    subscriptions[1].write(frameRecord({ runtime_id: "runtime-b" }));
    await screen.findByRole("img", { name: "Browser page" });
    subscriptions[1].write(
      frameStreamRecord({ type: "error", status: 410, detail: "tab gone" }),
    );
    await screen.findByRole("heading", { name: "This browser tab is closed" });
    expect(screen.queryByRole("img")).not.toBeInTheDocument();
    expect(subscriptions[1].signal.aborted).toBe(true);
    expect(decoder.revoke).toHaveBeenCalledTimes(2);
  });

  it("resizes on mount and observation without waiting for any stream frame", async () => {
    const { subscriptions, resizes } = controlledStreams();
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
    render(<ProjectBrowserTabSurface tabId="tab-b" />);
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
    await waitFor(() => expect(subscriptions).toHaveLength(1));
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
    await waitFor(() => expect(subscriptions).toHaveLength(2));
    expect(subscriptions[0].signal.aborted).toBe(true);
  });

  it("decodes one frame at a time, drops superseded frames and keeps only good pixels", async () => {
    const { subscriptions } = controlledStreams();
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
    const { unmount } = render(<ProjectBrowserTabSurface tabId="tab-b" />);
    await waitFor(() => expect(subscriptions).toHaveLength(1));
    const { write } = subscriptions[0];
    write(frameRecord({ url: "https://example.test/first" }));
    await waitFor(() => expect(decode).toHaveBeenCalledTimes(1));
    for (let i = 0; i < 12; i++)
      write(frameRecord({ url: `https://example.test/frame-${i}` }));
    // A terminal record acts as a read barrier: all twelve records arrived while decode is pending.
    write(
      frameStreamRecord({
        type: "error",
        status: 503,
        detail: "stream interrupted",
      }),
    );
    await screen.findByText("stream interrupted");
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
    await waitFor(() => expect(subscriptions).toHaveLength(2));
    decode.mockRejectedValueOnce(new Error("bad JPEG"));
    subscriptions[1].write(
      frameRecord({ url: "https://example.test/corrupt" }),
    );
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
    let body: Record<string, unknown> = stopped;
    let release: () => void = () => undefined;
    let gate: Promise<void> = Promise.resolve();
    server.use(
      http.post("*/v1/browser/project/status", async () => {
        await gate;
        return HttpResponse.json(body);
      }),
      http.post("*/v1/browser/project/resize", () =>
        HttpResponse.json({ applied: true }),
      ),
      http.post("*/v1/browser/project/frames/subscribe", () =>
        frameStreamResponse(),
      ),
    );
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const { store } = render(<HintSubscriber />, {
      preloadedState: { chat },
    });
    store.dispatch(openTab(`chat:${chatId}`));
    await store.dispatch(
      browserApi.endpoints.projectBrowserStatus.initiate(undefined),
    );
    body = liveStatus;
    gate = new Promise((resolve) => {
      release = resolve;
    });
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
    render(<ProjectBrowserTabSurface tabId="tab-b" />, { store });
    await new Promise((resolve) => setTimeout(resolve, 150));
    expect(
      screen.queryByRole("heading", { name: "This browser tab is closed" }),
    ).not.toBeInTheDocument();
    release();
    expect(
      await screen.findByRole("img", { name: "Browser page" }),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("heading", { name: "This browser tab is closed" }),
    ).not.toBeInTheDocument();
  });

  it("refetches the shared status when a view mounts", async () => {
    let statuses = 0;
    server.use(
      http.post("*/v1/browser/project/status", () => {
        statuses += 1;
        return HttpResponse.json(liveStatus);
      }),
      http.post("*/v1/browser/project/resize", () =>
        HttpResponse.json({ applied: true }),
      ),
      http.post("*/v1/browser/project/frames/subscribe", () =>
        frameStreamResponse(),
      ),
    );
    const chat = createDefaultChatState();
    const { store } = render(<HintSubscriber />, {
      preloadedState: { chat },
    });
    await store.dispatch(
      browserApi.endpoints.projectBrowserStatus.initiate(undefined),
    );
    const before = statuses;
    render(<ProjectBrowserTabSurface tabId="tab-b" />, { store });
    await waitFor(() => expect(statuses).toBeGreaterThan(before));
  });

  it("opens a live browser tab for the owning chat from the closed state", async () => {
    let running = false;
    let starts = 0;
    const tabRequests: unknown[] = [];
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const runningStatus = () => ({
      ...liveStatus,
      tabs: [{ ...liveStatus.tabs[0], tab_id: "tab-new", last_chat: chatId }],
    });
    server.use(
      http.post("*/v1/browser/project/status", () =>
        HttpResponse.json(running ? runningStatus() : stopped),
      ),
      http.post("*/v1/browser/project/start", () => {
        starts += 1;
        running = true;
        return HttpResponse.json({ ...liveStatus, tabs: [] });
      }),
      http.post("*/v1/browser/project/tab", async ({ request }) => {
        tabRequests.push(await request.json());
        return HttpResponse.json({
          ...runningStatus(),
          new_tab_id: "tab-new",
        });
      }),
    );
    const { store } = render(<ProjectBrowserTabSurface tabId="tab-dead" />, {
      preloadedState: { chat },
    });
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
      server.use(
        http.post("*/v1/browser/project/status", () =>
          HttpResponse.json(statusBody),
        ),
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
      const { store } = render(<ProjectBrowserTabSurface tabId="tab-dead" />, {
        preloadedState: { chat },
      });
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

  it("shows the closed state when the browser is still not running after a hint", async () => {
    let statuses = 0;
    server.use(
      http.post("*/v1/browser/project/status", () => {
        statuses += 1;
        return HttpResponse.json(stopped);
      }),
    );
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const { store } = render(<HintSubscriber />, {
      preloadedState: { chat },
    });
    store.dispatch(openTab(`chat:${chatId}`));
    store.dispatch(hintFor(chatId, "tab-b"));
    render(<ProjectBrowserTabSurface tabId="tab-b" />, { store });
    expect(
      await screen.findByRole("heading", {
        name: "This browser tab is closed",
      }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Open browser for this chat" }),
    ).toBeInTheDocument();
    expect(statuses).toBeGreaterThanOrEqual(1);
  });

  it("ignores the status of a mutation that was already running when the hint arrived", async () => {
    let releaseNavigate: () => void = () => undefined;
    const navigateGate = new Promise<void>((resolve) => {
      releaseNavigate = resolve;
    });
    let releaseStatus: () => void = () => undefined;
    let statusGate: Promise<void> = Promise.resolve();
    const before = { ...liveStatus, tabs: [liveStatus.tabs[0]] };
    let body: Record<string, unknown> = before;
    server.use(
      http.post("*/v1/browser/project/status", async () => {
        await statusGate;
        return HttpResponse.json(body);
      }),
      http.post("*/v1/browser/project/navigate", async () => {
        await navigateGate;
        return HttpResponse.json(before);
      }),
      http.post("*/v1/browser/project/resize", () =>
        HttpResponse.json({ applied: true }),
      ),
      http.post("*/v1/browser/project/frames/subscribe", () =>
        frameStreamResponse(),
      ),
    );
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const { store } = render(<HintSubscriber />, {
      preloadedState: { chat },
    });
    store.dispatch(openTab(`chat:${chatId}`));
    await store.dispatch(
      browserApi.endpoints.projectBrowserStatus.initiate(undefined),
    );
    const navigation = store.dispatch(
      browserApi.endpoints.projectBrowserNavigate.initiate({
        op: "reload",
        tab_id: "tab-a",
      }),
    );
    statusGate = new Promise((resolve) => {
      releaseStatus = resolve;
    });
    body = liveStatus;
    store.dispatch(hintFor(chatId, "tab-b"));
    render(<ProjectBrowserTabSurface tabId="tab-b" />, { store });
    releaseNavigate();
    await navigation;
    await new Promise((resolve) => setTimeout(resolve, 100));
    expect(
      screen.queryByRole("heading", { name: "This browser tab is closed" }),
    ).not.toBeInTheDocument();
    releaseStatus();
    expect(
      await screen.findByRole("img", { name: "Browser page" }),
    ).toBeInTheDocument();
  });
});

describe("Project browser tab surface: review round 5", () => {
  it("keeps a dead view in a running browser and shows the failure of reopening it", async () => {
    let statuses = 0;
    let releaseTab: () => void = () => undefined;
    const tabGate = new Promise<void>((resolve) => {
      releaseTab = resolve;
    });
    server.use(
      http.post("*/v1/browser/project/status", () => {
        statuses += 1;
        return HttpResponse.json({ ...liveStatus, tabs: [] });
      }),
      http.post("*/v1/browser/project/tab", async () => {
        await tabGate;
        return HttpResponse.json(
          { detail: "Too many browser tabs" },
          { status: 409 },
        );
      }),
    );
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const { store } = render(<ProjectBrowserTabSurface tabId="tab-dead" />, {
      preloadedState: { chat },
    });
    store.dispatch(openTab(`chat:${chatId}`));
    store.dispatch(showBrowserTabForChat({ chatId, tabId: "tab-dead" }));
    await screen.findByRole("heading", { name: "This browser tab is closed" });
    await waitFor(() => expect(statuses).toBeGreaterThanOrEqual(1));
    expect(selectBrowserViewOwners(store.getState())).toEqual({
      "tab-dead": chatId,
    });
    const before = statuses;
    fireEvent.click(
      screen.getByRole("button", { name: "Open browser for this chat" }),
    );
    await waitFor(() => expect(statuses).toBeGreaterThan(before));
    await new Promise((resolve) => setTimeout(resolve, 50));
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

  it("confirms a hint for an unmounted view after an in-flight status request settles", async () => {
    let calls = 0;
    let release: () => void = () => undefined;
    let gate: Promise<void> = Promise.resolve();
    server.use(
      http.post("*/v1/browser/project/status", async () => {
        calls += 1;
        await gate;
        return HttpResponse.json(liveStatus);
      }),
    );
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const { store } = render(<HintSubscriber />, {
      preloadedState: { chat },
    });
    store.dispatch(openTab(`chat:${chatId}`));
    gate = new Promise((resolve) => {
      release = resolve;
    });
    const inFlight = store.dispatch(
      browserApi.endpoints.projectBrowserStatus.initiate(undefined),
    );
    await waitFor(() => expect(calls).toBe(1));
    store.dispatch(hintFor(chatId, "tab-b"));
    expect(selectBrowserTabAwaitingStatus(store.getState(), "tab-b")).toBe(
      true,
    );
    gate = Promise.resolve();
    release();
    await inFlight;
    await waitFor(() => expect(calls).toBe(2));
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
    server.use(
      http.post("*/v1/browser/project/status", () =>
        HttpResponse.json(stopped),
      ),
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
    const { store } = render(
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
    await new Promise((resolve) => setTimeout(resolve, 50));
    releaseStart();
    await waitFor(() =>
      expect(selectBrowserViewOwners(store.getState())).toEqual({
        "tab-new": chatId,
      }),
    );
    await new Promise((resolve) => setTimeout(resolve, 100));
    expect(starts).toBe(1);
    expect(tabRequests).toEqual([{ op: "new", chat_id: chatId }]);
  });
});
