import type { ReactNode } from "react";
import { act as rtlAct, renderHook } from "@testing-library/react";
import { Provider } from "react-redux";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { mockChatBus, PROJECT } from "../../../__tests__/chatBusFixture";
import { setUpStore, type AppStore } from "../../../app/store";
import { draftConnectionUsable } from "../../../features/Chat/Thread/draftSettings";
import {
  updateConfig,
  type Config,
} from "../../../features/Config/configSlice";
import {
  selectBrowserOnline,
  selectConnectionProblem,
  selectEngineNetworkAvailable,
  selectIsFullyConnected,
} from "../../../features/Connection";
import { useBrowserOnlineStatus } from "../../../hooks/useBrowserOnlineStatus";
import { useGetPing } from "../../../hooks/useGetPing";
import { startEventBus, stopEventBus } from "./store";

const act = rtlAct as unknown as {
  (callback: () => Promise<void>): Promise<void>;
  (callback: () => void): void;
};

const prefix = `/p/${PROJECT}`;
const workspace = `http://127.0.0.1:8488${prefix}/`;
const happyDOM = (
  window as unknown as { happyDOM: { setURL(url: string): void } }
).happyDOM;
const originalUrl = window.location.href;
let store: AppStore;

function setup(config: Partial<Config> = {}) {
  store = setUpStore({
    config: {
      host: "web",
      surface: "workspace",
      engineServed: true,
      lspPort: 8488,
      themeProps: {},
      ...config,
    },
  });
  return renderHook(
    () => {
      useBrowserOnlineStatus();
      return useGetPing();
    },
    {
      wrapper: ({ children }: { children: ReactNode }) => (
        <Provider store={store}>{children}</Provider>
      ),
    },
  );
}

async function advance(ms = 0) {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(ms);
  });
}

beforeEach(() => {
  vi.useFakeTimers();
  vi.spyOn(navigator, "onLine", "get").mockReturnValue(false);
  happyDOM.setURL(workspace);
  vi.stubGlobal("__REFACT_DAEMON_PROJECT_API_PREFIX__", prefix);
});

afterEach(() => {
  store.dispatch(stopEventBus());
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  happyDOM.setURL(originalUrl);
});

describe("loopback-only daemon GUI", () => {
  it("opens the existing project stream offline and requires both admission and ready health", async () => {
    const bus = mockChatBus();
    const { result } = setup();
    act(() => store.dispatch(startEventBus()));
    await advance();

    expect(bus.fetchMock).toHaveBeenNthCalledWith(
      1,
      "/v1/event-bus",
      expect.objectContaining({
        credentials: "same-origin",
        redirect: "error",
        headers: { Accept: "text/event-stream" },
      }),
    );
    expect(bus.controls[0].replace).toEqual([
      {
        topic: "worker.health",
        scope: { kind: "project", project_id: PROJECT },
      },
    ]);
    expect(result.current.connection.status).toBe("connected");
    expect(selectEngineNetworkAvailable(store.getState())).toBe(false);

    const ready = { state: "ready", instance_id: "worker-fixture" };
    bus.emit({
      v: 1,
      topic: "worker.health",
      scope: { kind: "project", project_id: PROJECT },
      type: "snapshot",
      epoch: "health-test",
      seq: "0",
      subscription_revision: 1,
      payload: ready,
    });
    await advance();

    expect(result.current.data).toEqual(ready);
    expect(navigator.onLine).toBe(false);
    expect(selectBrowserOnline(store.getState())).toBe(false);
    expect(selectIsFullyConnected(store.getState())).toBe(true);
    expect(selectConnectionProblem(store.getState())).toBeNull();
    expect(draftConnectionUsable(store.getState())).toBe(true);
    act(() => window.dispatchEvent(new Event("offline")));
    expect(bus.streams[0].signal?.aborted).toBe(false);
    expect(selectIsFullyConnected(store.getState())).toBe(true);

    bus.end();
    await advance();
    expect(selectIsFullyConnected(store.getState())).toBe(false);
    expect(draftConnectionUsable(store.getState())).toBe(false);
    expect(selectConnectionProblem(store.getState())).toBe(
      "Backend server unreachable",
    );
  });

  it("reports an unavailable local daemon and retries on backoff, not browser events", async () => {
    const fetchMock = vi.fn<typeof fetch>().mockRejectedValue(new TypeError());
    vi.stubGlobal("fetch", fetchMock);
    const { result } = setup();
    act(() => store.dispatch(startEventBus()));
    await advance();

    expect(result.current.connection).toMatchObject({
      status: "reconnecting",
      error: { message: "Waiting to reconnect to event bus" },
    });
    expect(selectEngineNetworkAvailable(store.getState())).toBe(false);
    expect(selectConnectionProblem(store.getState())).toBe(
      "Backend server unreachable",
    );
    act(() => window.dispatchEvent(new Event("offline")));
    vi.spyOn(navigator, "onLine", "get").mockReturnValue(true);
    act(() => window.dispatchEvent(new Event("online")));
    await advance(199);
    expect(fetchMock).toHaveBeenCalledTimes(1);
    vi.spyOn(navigator, "onLine", "get").mockReturnValue(false);
    act(() => window.dispatchEvent(new Event("offline")));
    await advance(201);
    expect(fetchMock).toHaveBeenCalledTimes(2);
    expect(selectEngineNetworkAvailable(store.getState())).toBe(false);
  });

  it.each([401, 403])(
    "keeps HTTP %i terminal even on the local daemon",
    async (status) => {
      const fetchMock = vi
        .fn<typeof fetch>()
        .mockResolvedValue(new Response(null, { status }));
      vi.stubGlobal("fetch", fetchMock);
      const { result } = setup();
      act(() => store.dispatch(startEventBus()));
      await advance(60_000);
      expect(fetchMock).toHaveBeenCalledOnce();
      expect(result.current.connection).toMatchObject({
        status: "failed",
        error: { code: "unauthorized", status },
      });
      expect(selectIsFullyConnected(store.getState())).toBe(false);
    },
  );

  it.each(["localhost", "[::1]"])(
    "opens the packaged dashboard’s daemon stream at %s",
    async (host) => {
      happyDOM.setURL(`http://${host}:8488/`);
      vi.stubGlobal("__REFACT_BOOTSTRAP_CONFIG__", { surface: "dashboard" });
      const fetchMock = vi
        .fn<typeof fetch>()
        .mockResolvedValue(new Response(null, { status: 401 }));
      vi.stubGlobal("fetch", fetchMock);
      setup({ surface: "dashboard" });
      act(() => store.dispatch(startEventBus()));
      await advance();
      expect(fetchMock).toHaveBeenCalledExactlyOnceWith(
        "/daemon/v1/event-bus",
        expect.objectContaining({
          credentials: "same-origin",
          redirect: "error",
        }),
      );
    },
  );

  it.each([
    {
      name: "a remotely served workspace",
      url: `https://remote.example${prefix}/`,
    },
    {
      name: "a lookalike localhost",
      url: `http://localhost.example${prefix}/`,
    },
    {
      name: "a mismatched project route",
      url: "http://127.0.0.1:8488/p/other/",
    },
    { name: "a direct worker route", url: "http://127.0.0.1:8488/" },
    {
      name: "an unmarked dashboard",
      url: "http://127.0.0.1:8488/",
      config: { surface: "dashboard" },
    },
    { name: "an IDE webview route", url: `${workspace}?refact_ide_bus=1` },
    { name: "a loopback dev server", config: { dev: true } },
    {
      name: "another port",
      config: { engineServed: false, lspUrl: "http://127.0.0.1:9000" },
    },
    { name: "an IDE", config: { host: "vscode" } },
  ] satisfies { name: string; url?: string; config?: Partial<Config> }[])(
    "leaves $name suspended offline",
    async ({ url, config }) => {
      if (url) happyDOM.setURL(url);
      const bus = mockChatBus();
      setup(config);
      act(() => store.dispatch(startEventBus()));
      await advance(60_000);
      expect(bus.fetchMock).not.toHaveBeenCalled();
      expect(store.getState().eventBus).toMatchObject({
        status: "reconnecting",
        error: { message: "Waiting for browser to come online" },
      });
      expect(selectConnectionProblem(store.getState())).toBe(
        "Browser is offline",
      );
    },
  );

  it("does not treat an off-origin document base as same-origin", async () => {
    const base = document.createElement("base");
    base.href = "http://127.0.0.1:9000/";
    document.head.append(base);
    try {
      const bus = mockChatBus();
      setup();
      act(() => store.dispatch(startEventBus()));
      await advance();
      expect(store.getState().eventBus.localDaemon).toBeUndefined();
      expect(bus.fetchMock).not.toHaveBeenCalled();
    } finally {
      base.remove();
    }
  });

  it("retires the local exception when config changes without changing the relative bus URL", async () => {
    const bus = mockChatBus();
    setup();
    act(() => store.dispatch(startEventBus()));
    await advance();
    expect(store.getState().eventBus.localDaemon).toBe(true);
    act(() => store.dispatch(updateConfig({ dev: true })));
    expect(bus.streams[0].signal?.aborted).toBe(true);
    expect(store.getState().eventBus.localDaemon).toBeUndefined();
    expect(store.getState().eventBus.error?.message).toBe(
      "Waiting for browser to come online",
    );
  });
});
