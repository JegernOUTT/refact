import type { PropsWithChildren } from "react";
import type { act as DomAct } from "react-dom/test-utils";
import { act as rtlAct, cleanup, renderHook } from "@testing-library/react";
import { Provider } from "react-redux";
import { afterEach, describe, expect, it, vi } from "vitest";
import { catalogEventBus } from "../__fixtures__/catalogEventBus";
import { setUpStore, type AppStore } from "../app/store";
import { startEventBus, stopEventBus } from "../services/refact/eventBus/store";
import { server } from "../utils/mockServer";
import { useVoiceInput } from "./useVoiceInput";

const act = rtlAct as typeof DomAct;

const stores: AppStore[] = [];

const status = (overrides: Record<string, unknown> = {}) => ({
  enabled: true,
  model_loaded: false,
  model_name: "base.en",
  is_downloading: false,
  download_progress: 0,
  ...overrides,
});

function createWrapper(host: "web" | "jetbrains" = "web") {
  const store = setUpStore({
    config:
      host === "web"
        ? {
            host,
            lspUrl: "http://127.0.0.1:8313",
            lspPort: 0,
            themeProps: {},
          }
        : { host, lspPort: 8001, themeProps: {} },
  });
  stores.push(store);
  const wrapper = ({ children }: PropsWithChildren) => (
    <Provider store={store}>{children}</Provider>
  );
  return {
    store,
    wrapper,
    start: () =>
      act(() => {
        store.dispatch(startEventBus());
      }),
  };
}

function recordRequests() {
  const requests: string[] = [];
  server.events.on("request:start", ({ request }) => {
    requests.push(`${request.method} ${new URL(request.url).pathname}`);
  });
  return requests;
}

const nonBusRequests = (requests: string[]) =>
  requests.filter((request) => !/\/v1\/event-bus(\/control)?$/.test(request));

async function pushStatus(
  bus: ReturnType<typeof catalogEventBus>,
  payload: unknown,
) {
  await act(async () => {
    await Promise.resolve();
    bus.update("voice.status", payload, "snapshot");
  });
}

afterEach(() => {
  cleanup();
  for (const store of stores.splice(0)) store.dispatch(stopEventBus());
  server.events.removeAllListeners();
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

describe("useVoiceInput", () => {
  it("follows pushed voice status snapshots and never reads the retired status route", async () => {
    const bus = catalogEventBus({
      "voice.status": status({ is_downloading: true, download_progress: 10 }),
    });
    const requests = recordRequests();
    const { wrapper, start } = createWrapper();
    const { result } = renderHook(() => useVoiceInput(vi.fn()), { wrapper });
    expect(result.current).toMatchObject({
      voiceEnabled: false,
      isDownloading: false,
      downloadProgress: 0,
      modelLoaded: false,
    });

    start();
    await vi.waitFor(() =>
      expect(result.current).toMatchObject({
        voiceEnabled: true,
        isDownloading: true,
        downloadProgress: 10,
        modelLoaded: false,
      }),
    );
    expect(bus.controls).toHaveLength(1);
    expect(bus.controls[0].replace?.map(({ topic }) => topic)).toEqual([
      "voice.status",
    ]);

    await pushStatus(
      bus,
      status({ is_downloading: true, download_progress: 55 }),
    );
    await vi.waitFor(() => expect(result.current.downloadProgress).toBe(55));

    await pushStatus(
      bus,
      status({ model_loaded: true, download_progress: 100 }),
    );
    await vi.waitFor(() =>
      expect(result.current).toMatchObject({
        isDownloading: false,
        modelLoaded: true,
        downloadProgress: 100,
      }),
    );
    expect(nonBusRequests(requests)).toEqual([]);
  });

  it("ignores a malformed status payload instead of trusting it", async () => {
    const bus = catalogEventBus({ "voice.status": status() });
    const { wrapper, start } = createWrapper();
    const { result } = renderHook(() => useVoiceInput(vi.fn()), { wrapper });
    start();
    await vi.waitFor(() => expect(result.current.voiceEnabled).toBe(true));

    await pushStatus(bus, { enabled: "yes" });
    await vi.waitFor(() => expect(result.current.voiceEnabled).toBe(false));
  });

  it("keeps voice disabled for the JetBrains host and never registers a voice interest", async () => {
    const bus = catalogEventBus({ "voice.status": status() });
    const requests = recordRequests();
    const post = vi.fn<(message: Record<string, unknown>) => void>();
    let deliver: (message: unknown) => void = () => undefined;
    vi.stubGlobal("refactIntellijEventBusV1", {
      send: post,
      subscribe: (receive: typeof deliver) => {
        deliver = receive;
        return () => {
          deliver = () => undefined;
        };
      },
    });
    const { wrapper, start } = createWrapper("jetbrains");
    const { result } = renderHook(() => useVoiceInput(vi.fn()), { wrapper });
    start();
    const anyOpenId: unknown = expect.any(Number);
    await vi.waitFor(() =>
      expect(post).toHaveBeenCalledWith({
        type: "eventBus/ready",
        openId: anyOpenId,
      }),
    );
    const tuple = {
      openId: post.mock.calls[0][0].openId,
      sessionId: 1,
      attachmentGeneration: 1,
    };
    const hello = {
      type: "eventBus/frame",
      ...tuple,
      payload: {
        v: 1,
        topic: "_bus",
        type: "hello",
        payload: {
          connection_id: "ide-connection",
          identity: {
            kind: "worker",
            instance_id: "worker-fixture",
            project_id: "project-fixture",
          },
          heartbeat_interval_ms: 15000,
          heartbeat_deadline_ms: 45000,
        },
      },
    };
    await act(() => {
      deliver({ type: "eventBus/opened", ...tuple });
      window.dispatchEvent(
        new MessageEvent("message", {
          source: window,
          origin: window.location.origin,
          data: hello,
        }),
      );
      return Promise.resolve();
    });
    expect(post).not.toHaveBeenCalledWith(
      expect.objectContaining({ type: "eventBus/control" }),
    );
    act(() => deliver(hello));
    await vi.waitFor(() =>
      expect(
        post.mock.calls.some(
          ([message]) => message.type === "eventBus/control",
        ),
      ).toBe(true),
    );

    const controls = post.mock.calls
      .map(([message]) => message)
      .filter((message) => message.type === "eventBus/control");
    expect(JSON.stringify(controls)).not.toContain("voice.");
    expect(result.current).toMatchObject({
      voiceEnabled: false,
      modelLoaded: false,
      isDownloading: false,
      downloadProgress: 0,
    });
    expect(requests).toEqual([]);
    expect(bus.opens).toHaveLength(0);
  });

  it("mounted during a model download makes no request but the single bus feed and its interest control for five minutes", async () => {
    vi.useFakeTimers({
      toFake: [
        "setTimeout",
        "clearTimeout",
        "setInterval",
        "clearInterval",
        "Date",
      ],
    });
    const bus = catalogEventBus({
      "voice.status": status({ is_downloading: true, download_progress: 37 }),
    });
    const requests = recordRequests();
    const { wrapper, start } = createWrapper();
    const { result } = renderHook(() => useVoiceInput(vi.fn()), { wrapper });
    start();
    await vi.waitFor(() =>
      expect(result.current).toMatchObject({
        isDownloading: true,
        downloadProgress: 37,
      }),
    );
    expect(requests).toEqual([
      "GET /v1/event-bus",
      "POST /v1/event-bus/control",
    ]);

    await act(async () => {
      for (let elapsed = 0; elapsed < 5 * 60_000; elapsed += 15_000) {
        await vi.advanceTimersByTimeAsync(15_000);
        bus.heartbeat();
      }
    });

    expect(result.current).toMatchObject({
      isDownloading: true,
      downloadProgress: 37,
    });
    expect(requests).toEqual([
      "GET /v1/event-bus",
      "POST /v1/event-bus/control",
    ]);
    expect(bus.opens).toHaveLength(1);
    expect(bus.controls).toHaveLength(1);
  });
});
