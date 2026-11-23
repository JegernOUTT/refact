import { http, HttpResponse } from "msw";
import { act } from "react-dom/test-utils";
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
  within,
} from "../../utils/test-utils";
import {
  browserApi,
  type ProjectBrowserInputHealth,
} from "../../services/refact/browser";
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
        return inputReceipt(inputHealth(inputs.length));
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

async function openInputSurface(
  tabHealth?: ProjectBrowserInputHealth,
  otherHealth?: ProjectBrowserInputHealth,
) {
  const { subscriptions, resizes } = controlledStreams();
  let statuses = 0;
  server.use(
    http.post("*/v1/browser/project/status", () => {
      statuses += 1;
      return HttpResponse.json({
        ...liveStatus,
        tabs: [
          { ...liveStatus.tabs[0], input: otherHealth },
          { ...liveStatus.tabs[1], input: tabHealth },
        ],
      });
    }),
  );
  const surface = render(paneView(true));
  const { store } = surface;
  await waitFor(() => expect(subscriptions).toHaveLength(1));
  subscriptions[0].write(frameRecord());
  const image = await screen.findByRole("img", { name: "Browser page" });
  return {
    ...surface,
    setStatusHealth: (health: ProjectBrowserInputHealth) => {
      tabHealth = health;
    },
    subscriptions,
    resizes,
    image,
    statuses: () => statuses,
    publishHealth: async (
      own: ProjectBrowserInputHealth | undefined,
      other?: ProjectBrowserInputHealth,
    ) => {
      tabHealth = own;
      otherHealth = other;
      await act(async () => {
        await store
          .dispatch(
            browserApi.endpoints.projectBrowserStatus.initiate(undefined, {
              forceRefetch: true,
              subscribe: false,
            }),
          )
          .unwrap();
      });
    },
  };
}

describe("Project browser input health", () => {
  it("keeps the frame stream on a refusal, drops unsent input, and recovers only from newer same-tab ready health", async () => {
    const gate = inputGate((count) =>
      count === 1 ? refusal() : inputReceipt(inputHealth(4)),
    );
    const { image, subscriptions, statuses, publishHealth, resizes } =
      await openInputSurface(inputHealth(1), inputHealth(10, backlog));
    const sink = sinkByName();
    expect(sink).not.toHaveAttribute("readonly");
    act(() => sink.focus());
    sendText("refused");
    sendText("queued and discarded");
    await waitFor(() =>
      expect(gate.requests).toMatchObject([{ text: "refused" }]),
    );
    const before = statuses();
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
    await waitFor(() => expect(statuses()).toBeGreaterThan(before));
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

    subscriptions[0].write(
      frameRecord({ url: "https://example.test/during-stall" }),
    );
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
    expect(subscriptions).toHaveLength(1);
    expect(subscriptions[0].signal.aborted).toBe(false);
  });

  it("preserves receipt health across a same-store remount while newer status is held", async () => {
    const gate = inputGate(() => refusal());
    const { store, unmount, subscriptions, statuses } = await openInputSurface(
      inputHealth(1),
    );
    sendText("refused");
    await waitFor(() => expect(gate.requests).toHaveLength(1));
    const beforeEntry = statuses();
    gate.release();
    await screen.findByText("Page not responding to input");
    await waitFor(() => {
      expect(statuses()).toBeGreaterThan(beforeEntry);
      expect(
        browserApi.endpoints.projectBrowserStatus.select(undefined)(
          store.getState(),
        ).isSuccess,
      ).toBe(true);
    });
    unmount();

    let releaseStatus: () => void = () => undefined;
    const deferredStatus = new Promise<void>((resolve) => {
      releaseStatus = resolve;
    });
    const entered = vi.fn();
    server.use(
      http.post("*/v1/browser/project/status", async () => {
        entered();
        await deferredStatus;
        return HttpResponse.json({
          ...liveStatus,
          tabs: [
            liveStatus.tabs[0],
            { ...liveStatus.tabs[1], input: inputHealth(3) },
          ],
        });
      }),
    );
    try {
      render(paneView(true), { store });
      await waitFor(() => expect(entered).toHaveBeenCalled());
      await waitFor(() => expect(subscriptions).toHaveLength(2));
      subscriptions[1].write(frameRecord());
      await screen.findByRole("img", { name: "Browser page" });
      expect(sinkByName()).toHaveAttribute("readonly");
      expect(
        screen.getByText("Page not responding to input"),
      ).toBeInTheDocument();
      sendText("still blocked");
    } finally {
      releaseStatus();
    }
    await waitFor(() => expect(sinkByName()).not.toHaveAttribute("readonly"));
    expect(gate.requests).toHaveLength(1);
    expect(subscriptions).toHaveLength(2);
  });

  it("recovers through the two-second status poll without restarting the frame stream", async () => {
    const gate = inputGate(() => refusal());
    const { store, subscriptions, statuses, setStatusHealth } =
      await openInputSurface(inputHealth(1));
    sendText("refused");
    await waitFor(() => expect(gate.requests).toHaveLength(1));
    const beforeEntry = statuses();
    gate.release();
    await screen.findByText("Page not responding to input");
    await waitFor(() => {
      expect(statuses()).toBeGreaterThan(beforeEntry);
      expect(
        browserApi.endpoints.projectBrowserStatus.select(undefined)(
          store.getState(),
        ).isSuccess,
      ).toBe(true);
    });
    expect(sinkByName()).toHaveAttribute("readonly");
    const afterEntry = statuses();
    setStatusHealth(inputHealth(3));
    await screen.findByText("Page input resumed.", undefined, {
      timeout: 3500,
    });
    expect(statuses()).toBe(afterEntry + 1);
    expect(sinkByName()).not.toHaveAttribute("readonly");
    expect(subscriptions).toHaveLength(1);
    expect(subscriptions[0].signal.aborted).toBe(false);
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
    const { publishHealth, subscriptions, rerender } = await openInputSurface();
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
    rerender(paneView(true));
    expect(screen.getByText(last_error.detail)).toBeVisible();
    expect(warningRegion).not.toHaveTextContent(last_error.detail);
    await waitFor(() => expect(subscriptions).toHaveLength(2));
    subscriptions[1].write(frameRecord());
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
    expect(subscriptions).toHaveLength(2);
  });

  it.each([
    ["an older ready receipt", () => inputReceipt(inputHealth(2))],
    ["a legacy 200 receipt", () => HttpResponse.json({ ok: true })],
  ] as const)("does not clear a newer stall on %s", async (_label, reply) => {
    const gate = inputGate(reply);
    const { publishHealth, subscriptions } = await openInputSurface(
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
    expect(subscriptions).toHaveLength(1);
  });

  it("drops only gestures queued before the recovery when a stalled response arrives late", async () => {
    const gate = inputGate((count) =>
      count === 1 ? refusal() : inputReceipt(inputHealth(5)),
    );
    const { publishHealth, subscriptions } = await openInputSurface(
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
    expect(subscriptions).toHaveLength(1);
  });

  it("uses the reconnect flow for unavailable input and accepts a newer connection epoch", async () => {
    const gate = inputGate(() => inputReceipt(inputHealth(2, unavailable)));
    const { publishHealth, subscriptions } = await openInputSurface(
      inputHealth(1),
    );
    sendText("connection lost");
    sendText("unsent");
    await waitFor(() => expect(gate.requests).toHaveLength(1));
    gate.release();
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Browser input connection was lost",
    );
    await waitFor(() => expect(subscriptions).toHaveLength(2));
    subscriptions[1].write(frameRecord());
    await waitFor(() => expect(sinkByName()).toBeDisabled());
    await publishHealth(inputHealth(0, undefined, { connection_epoch: 2 }));
    await waitFor(() => expect(sinkByName()).toBeEnabled());
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(gate.requests).toHaveLength(1);
  });

  it("keeps the serial queue flowing on legacy 200 receipts and status without health", async () => {
    const gate = inputGate(() => HttpResponse.json({ ok: true }));
    const { subscriptions } = await openInputSurface();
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
    expect(subscriptions).toHaveLength(1);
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
    const { subscriptions } = await openInputSurface(inputHealth(1));
    sendText("uncertain");
    sendText("dropped");
    await waitFor(() => expect(gate.requests).toHaveLength(1));
    gate.release();
    await screen.findByRole("alert");
    await waitFor(() => expect(subscriptions).toHaveLength(2));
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
    const { subscriptions } = await openInputSurface();
    sendText("not sent");
    sendText("dropped");
    await waitFor(() => expect(gate.requests).toHaveLength(1));
    gate.release();
    expect(await screen.findByRole("alert")).toHaveTextContent(detail);
    expect(gate.requests).toHaveLength(1);
    expect(subscriptions).toHaveLength(1);
    expect(subscriptions[0].signal.aborted).toBe(false);
  });

  it("reconnects for an unrelated 503 even if its detail matches the old shutdown text", async () => {
    const detail = "the engine is shutting down; the input was not sent";
    const gate = inputGate(() =>
      HttpResponse.json({ detail, code: "unavailable" }, { status: 503 }),
    );
    const { subscriptions } = await openInputSurface(inputHealth(1));
    sendText("uncertain");
    sendText("dropped");
    await waitFor(() => expect(gate.requests).toHaveLength(1));
    gate.release();
    expect(await screen.findByRole("alert")).toHaveTextContent(detail);
    await waitFor(() => expect(subscriptions).toHaveLength(2));
    expect(gate.requests).toHaveLength(1);
  });
});

describe("Project browser live frame lifetime", () => {
  it("displays a mismatched viewport only when the frame disables spatial input", async () => {
    const { subscriptions } = controlledStreams();
    const gate = inputGate();
    gate.release();
    render(paneView(true));
    await waitFor(() => expect(subscriptions).toHaveLength(1));
    const { write } = subscriptions[0];
    const viewport = { width: 1280, height: 720, device_scale_factor: 2 };
    write(frameRecord({ spatial_input: false, viewport }));
    const image = await screen.findByRole("img", { name: "Browser page" });
    expect(screen.getByText(spatialHint)).toBeVisible();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    const sink = sinkByName();
    expect(sink).toBeEnabled();
    expect(sink).toHaveAccessibleDescription(spatialHint);
    const bounds = vi
      .spyOn(image, "getBoundingClientRect")
      .mockReturnValue(new DOMRect(0, 0, 800, 400));
    fireEvent.click(image, { clientX: 400, clientY: 200 });
    fireEvent.wheel(image, { clientX: 400, clientY: 200, deltaY: 100 });
    expect(bounds).not.toHaveBeenCalled();
    fireEvent.keyDown(sink, { key: "Enter" });
    sendText("still available");
    await waitFor(() =>
      expect(gate.requests).toEqual([
        { ...inputTarget, kind: "key", key: "Enter", modifiers: [] },
        { ...inputTarget, kind: "text", text: "still available" },
      ]),
    );

    write(frameRecord({ spatial_input: true, viewport }));
    await waitFor(() => expect(sink).toBeDisabled());
    expect(image).toBeInTheDocument();
    expect(decoder.decode).toHaveBeenCalledTimes(1);
    write(frameRecord({ spatial_revision: "trusted" }));
    await waitFor(() => expect(image).not.toBeInTheDocument());
    expect(sink).toBeEnabled();
    expect(screen.queryByText(spatialHint)).not.toBeInTheDocument();
    clickInFrame();
    await waitFor(() => expect(gate.requests).toHaveLength(3));
    expect(gate.requests[2]).toMatchObject({
      kind: "click",
      spatial_revision: "trusted",
      x: 400,
      y: 200,
    });
  });

  it.each([
    ["spatial input flag", { spatial_input: false, spatial_revision: "first" }],
    ["spatial revision", { spatial_revision: "second" }],
  ] as const)(
    "drops queued spatial input when the header changes the %s, even without its JPEG",
    async (_, next) => {
      const { subscriptions } = controlledStreams();
      const gate = inputGate();
      render(paneView(true));
      await waitFor(() => expect(subscriptions).toHaveLength(1));
      const { write } = subscriptions[0];
      write(frameRecord({ spatial_revision: "first" }));
      const first = await screen.findByRole("img", { name: "Browser page" });
      sendText("in flight");
      await waitFor(() => expect(gate.requests).toHaveLength(1));
      clickInFrame();
      fireEvent.wheel(first, { clientX: 400, clientY: 200, deltaY: 100 });
      sendText("queued text");
      const update = frameRecord(next);
      const endOfHeader = 8 + new DataView(update.buffer).getUint32(0);
      write(update.subarray(0, endOfHeader));
      await screen.findByText(spatialHint);
      expect(first).toBeInTheDocument();
      expect(decoder.decode).toHaveBeenCalledTimes(1);
      gate.release();

      await waitFor(() =>
        expect(gate.requests).toEqual([
          { ...inputTarget, kind: "text", text: "in flight" },
          { ...inputTarget, kind: "text", text: "queued text" },
        ]),
      );
      write(update.subarray(endOfHeader));
      await waitFor(() => expect(first).not.toBeInTheDocument());
    },
  );

  it.each([
    [
      "the spatial input flag changes and then recovers",
      { spatial_input: false, spatial_revision: "first" },
      { spatial_revision: "first" },
    ],
    ["the spatial revision changes", { spatial_revision: "second" }, undefined],
  ] as const)(
    "does not complete a press when %s",
    async (_, next, recovered) => {
      const { subscriptions } = controlledStreams();
      const gate = inputGate();
      gate.release();
      render(paneView(true));
      await waitFor(() => expect(subscriptions).toHaveLength(1));
      const { write } = subscriptions[0];
      write(frameRecord({ spatial_revision: "first" }));
      const first = await screen.findByRole("img", { name: "Browser page" });
      fireEvent.pointerDown(first, { clientX: 400, clientY: 200 });
      write(frameRecord(next));
      await waitFor(() => expect(first).not.toBeInTheDocument());
      if (recovered) {
        const displayOnly = screen.getByRole("img", { name: "Browser page" });
        write(frameRecord(recovered));
        await waitFor(() => expect(displayOnly).not.toBeInTheDocument());
      }
      const current = screen.getByRole("img", { name: "Browser page" });
      const bounds = vi
        .spyOn(current, "getBoundingClientRect")
        .mockReturnValue(new DOMRect(0, 0, 800, 400));
      fireEvent.pointerUp(current, { clientX: 400, clientY: 200 });
      fireEvent.click(current, { clientX: 400, clientY: 200 });
      expect(bounds).not.toHaveBeenCalled();

      fireEvent.pointerDown(current, { clientX: 400, clientY: 200 });
      fireEvent.pointerUp(current, { clientX: 400, clientY: 200 });
      fireEvent.click(current, { clientX: 400, clientY: 200 });
      await waitFor(() => expect(gate.requests).toHaveLength(1));
      expect(gate.requests[0]).toMatchObject({
        kind: "click",
        spatial_revision: recovered?.spatial_revision ?? next.spatial_revision,
      });
    },
  );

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

  it("does not lose a display-only fence when the JPEG is coalesced away", async () => {
    const { subscriptions } = controlledStreams();
    const gate = inputGate();
    render(paneView(true));
    await waitFor(() => expect(subscriptions).toHaveLength(1));
    const { write } = subscriptions[0];
    const trusted = { spatial_revision: "trusted" };
    write(frameRecord(trusted));
    const image = await screen.findByRole("img", { name: "Browser page" });
    let decode: () => void = () => undefined;
    decoder.decode.mockImplementationOnce(
      () =>
        new Promise<void>((r) => {
          decode = r;
        }),
    );
    write(frameRecord(trusted));
    await waitFor(() => expect(decoder.decode).toHaveBeenCalledTimes(2));
    sendText("in flight");
    await waitFor(() => expect(gate.requests).toHaveLength(1));
    expect(clickInFrame()).toHaveBeenCalled();
    sendText("queued text");
    fireEvent.pointerDown(image, { clientX: 400, clientY: 200 });

    const displayOnly = frameRecord({ ...trusted, spatial_input: false });
    const recovered = frameRecord(trusted);
    const coalesced = new Uint8Array(displayOnly.length + recovered.length);
    coalesced.set(displayOnly);
    coalesced.set(recovered, displayOnly.length);
    write(coalesced);
    await screen.findByText(spatialHint);
    expect(image).toBeInTheDocument();
    expect(decoder.decode).toHaveBeenCalledTimes(2);

    gate.release();
    await waitFor(() =>
      expect(gate.requests).toEqual([
        { ...inputTarget, kind: "text", text: "in flight" },
        { ...inputTarget, kind: "text", text: "queued text" },
      ]),
    );
    let decodeRecovery: () => void = () => undefined;
    decoder.decode.mockImplementationOnce(
      () =>
        new Promise<void>((r) => {
          decodeRecovery = r;
        }),
    );
    decode();
    await waitFor(() => expect(decoder.decode).toHaveBeenCalledTimes(3));
    expect(screen.getByText(spatialHint)).toBeVisible();
    decodeRecovery();
    await waitFor(() => expect(screen.queryByText(spatialHint)).toBeNull());
    const current = screen.getByRole("img", { name: "Browser page" });
    expect(current).not.toBe(image);
    expect(decoder.decode).toHaveBeenCalledTimes(3);
    const bounds = vi
      .spyOn(current, "getBoundingClientRect")
      .mockReturnValue(new DOMRect(0, 0, 800, 400));
    fireEvent.pointerUp(current, { clientX: 400, clientY: 200 });
    fireEvent.click(current, { clientX: 400, clientY: 200 });
    expect(bounds).not.toHaveBeenCalled();

    fireEvent.pointerDown(current, { clientX: 400, clientY: 200 });
    fireEvent.click(current, { clientX: 400, clientY: 200 });
    await waitFor(() => expect(gate.requests).toHaveLength(3));
    expect(gate.requests[2]).toMatchObject({ kind: "click", ...trusted });
  });

  it.each(["displayed", "next"])(
    "only routes to a decoding replacement's predecessor when the receipt fence still matches (%s)",
    async (next) => {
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
      subscriptions[0].write(frameRecord({ spatial_revision: next }));
      await waitFor(() => expect(decoder.decode).toHaveBeenCalledTimes(2));
      expect(image).toBeInTheDocument();
      const bounds = vi
        .spyOn(image, "getBoundingClientRect")
        .mockReturnValue(new DOMRect(0, 0, 800, 400));
      fireEvent.click(image, { clientX: 400, clientY: 200 });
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
