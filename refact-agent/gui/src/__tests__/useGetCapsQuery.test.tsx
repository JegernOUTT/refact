import React from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, renderHook, waitFor } from "@testing-library/react";
import { Provider } from "react-redux";
import { act } from "react-dom/test-utils";
import { http, HttpResponse } from "msw";
import { catalogEventBus } from "../__fixtures__/catalogEventBus";
import { setUpStore, type AppStore } from "../app/store";
import { EMPTY_CAPS_RESPONSE, STUB_CAPS_RESPONSE } from "../__fixtures__/caps";
import { useGetCapsQuery } from "../hooks/useGetCapsQuery";
import { useGetCapsQuery as useServiceCapsQuery } from "../services/refact/caps";
import { startEventBus, stopEventBus } from "../services/refact/eventBus/store";
import {
  topicKeyId,
  type Topic,
  type TopicKey,
} from "../services/refact/eventBus/protocol";
import { server } from "../utils/mockServer";
import { updateConfig } from "../features/Config/configSlice";

const capsKey: TopicKey = {
  topic: "catalog.caps",
  scope: { kind: "project", project_id: "project-fixture" },
};
const stores: AppStore[] = [];

function setup(config = {}) {
  const store = setUpStore({
    config: {
      apiKey: "test",
      lspPort: 0,
      themeProps: {},
      host: "web",
      lspUrl: "https://engine.example/p/project-fixture/v1/ping",
      ...config,
    },
  });
  stores.push(store);
  const wrapper = ({ children }: { children: React.ReactNode }) => (
    <Provider store={store}>{children}</Provider>
  );
  return { store, wrapper };
}

function startBus(store: AppStore) {
  act(() => {
    store.dispatch(startEventBus());
  });
}

function recordRequests() {
  const requests: { method: string; path: string; auth: string | null }[] = [];
  server.events.on("request:start", ({ request }) => {
    requests.push({
      method: request.method,
      path: new URL(request.url).pathname,
      auth: request.headers.get("authorization"),
    });
  });
  return requests;
}

function nonBusRequests(requests: { method: string; path: string }[]) {
  return requests
    .filter(({ path }) => !/\/v1\/event-bus(\/control)?$/.test(path))
    .map(({ method, path }) => `${method} ${path}`);
}

const capsSnapshot = (caps: unknown) => ({
  schema_version: 1,
  sections: { caps },
});
const capsChange = (value: unknown) => ({
  schema_version: 1,
  section: "caps",
  value,
});

afterEach(() => {
  cleanup();
  for (const store of stores.splice(0)) store.dispatch(stopEventBus());
  server.events.removeAllListeners();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe("useGetCapsQuery", () => {
  it("shares push state with all caps consumers and never polls startup or empty caps", async () => {
    const bus = catalogEventBus({ "catalog.caps": capsSnapshot(null) });
    const requests = recordRequests();
    const { store, wrapper } = setup();
    const first = renderHook(() => useGetCapsQuery(), { wrapper });
    const second = renderHook(() => useServiceCapsQuery(), { wrapper });
    expect(first.result.current.isLoading).toBe(true);

    startBus(store);
    await waitFor(() =>
      expect(
        store.getState().eventBus.byKey[topicKeyId(capsKey)]?.frame,
      ).toBeDefined(),
    );
    expect(first.result.current.isLoading).toBe(true);
    expect(bus.opens).toHaveLength(1);
    expect(bus.controls).toHaveLength(1);
    expect(bus.controls[0].replace?.map(({ topic }) => topic).sort()).toEqual([
      "catalog.caps",
      "worker.health",
    ]);

    act(() => {
      bus.update("catalog.caps", capsChange(EMPTY_CAPS_RESPONSE));
    });
    await waitFor(() =>
      expect(second.result.current.data?.chat_models).toEqual({}),
    );

    vi.useFakeTimers({
      toFake: [
        "setTimeout",
        "clearTimeout",
        "setInterval",
        "clearInterval",
        "Date",
      ],
    });
    await act(async () => {
      window.dispatchEvent(new Event("focus"));
      window.dispatchEvent(new Event("online"));
      document.dispatchEvent(new Event("visibilitychange"));
      store.dispatch(updateConfig({ themeProps: {} }));
      await vi.advanceTimersByTimeAsync(15_000);
      bus.heartbeat();
      await vi.advanceTimersByTimeAsync(16_000);
    });
    vi.useRealTimers();
    expect(bus.opens).toHaveLength(1);
    expect(bus.controls).toHaveLength(1);
    expect(nonBusRequests(requests)).toEqual([]);

    act(() => {
      bus.update("catalog.caps", capsChange(STUB_CAPS_RESPONSE));
    });
    await waitFor(() =>
      expect(first.result.current.data?.chat_default_model).toBe("gpt-4o"),
    );
    expect(second.result.current.data).toEqual(first.result.current.data);
    expect(first.result.current.data).not.toHaveProperty("endpoint_template");
    expect(first.result.current.data?.chat_models["gpt-4o"]).not.toHaveProperty(
      "tokenizer",
    );
    expect(
      first.result.current.data?.chat_models["openai/gpt-4o"].pricing,
    ).toEqual({ prompt: 2.5, generated: 10, cache_read: 1.25 });

    act(() => {
      bus.update("catalog.caps", capsChange({ status: "unavailable" }));
    });
    await waitFor(() => expect(first.result.current.isError).toBe(true));
    expect(first.result.current.error).toBe(
      "Model capabilities could not be loaded.",
    );
    expect(second.result.current.data).toBeUndefined();
    expect(bus.opens).toHaveLength(1);
    expect(bus.controls).toHaveLength(1);
    expect(nonBusRequests(requests)).toEqual([]);
  });

  it("isolates project and API-key changes and retries with a scoped bus reset instead of HTTP", async () => {
    const overrides: Partial<Record<Topic, unknown>> = {
      "catalog.caps": capsSnapshot({
        ...STUB_CAPS_RESPONSE,
        chat_default_model: "project-one",
      }),
    };
    const bus = catalogEventBus(overrides);
    const requests = recordRequests();
    server.use(
      http.get("*/v1/event-bus", ({ request }) =>
        request.headers.get("authorization") === "Bearer second-secret" &&
        new URL(request.url).pathname.startsWith("/p/project-fixture/")
          ? new HttpResponse(null, { status: 401 })
          : undefined,
      ),
      http.get("*/v1/caps", () =>
        HttpResponse.json({
          ...STUB_CAPS_RESPONSE,
          chat_default_model: "not-from-bus",
        }),
      ),
    );
    const { store, wrapper } = setup();
    const { result } = renderHook(() => useGetCapsQuery(), { wrapper });
    startBus(store);
    await waitFor(() => expect(result.current.isSuccess).toBe(true));
    expect(result.current.data?.chat_default_model).toBe("project-one");

    act(() => {
      store.dispatch(updateConfig({ apiKey: "second-secret" }));
    });
    expect(result.current.data).toBeUndefined();
    await waitFor(() =>
      expect(result.current.connection.error?.status).toBe(401),
    );
    expect(result.current.isAuthError).toBe(false);
    expect(result.current.isError).toBe(false);
    expect(result.current.data).toBeUndefined();

    overrides["catalog.caps"] = capsSnapshot({
      ...STUB_CAPS_RESPONSE,
      chat_default_model: "project-two",
    });
    act(() => {
      store.dispatch(
        updateConfig({ lspUrl: "https://engine.example/other/v1/ping" }),
      );
    });
    expect(result.current.data).toBeUndefined();
    await waitFor(() => expect(result.current.isSuccess).toBe(true));
    expect(result.current.data?.chat_default_model).toBe("project-two");
    expect(result.current.isAuthError).toBe(false);
    expect(JSON.stringify(store.getState().eventBus)).not.toContain(
      "second-secret",
    );

    act(() => {
      bus.update("catalog.caps", { code: "unavailable" }, "unavailable");
    });
    await waitFor(() => expect(result.current.isError).toBe(true));
    expect(result.current.isAuthError).toBe(false);
    expect(result.current.data).toBeUndefined();

    const controlsBeforeRetry = bus.controls.length;
    overrides["catalog.caps"] = capsSnapshot({
      ...STUB_CAPS_RESPONSE,
      chat_default_model: "only-from-bus",
    });
    act(() => {
      result.current.refetch();
      result.current.refetch();
    });
    await waitFor(() =>
      expect(result.current.data?.chat_default_model).toBe("only-from-bus"),
    );
    expect(bus.controls).toHaveLength(controlsBeforeRetry + 1);
    const retry = bus.controls[controlsBeforeRetry];
    expect(retry.replace).toBeUndefined();
    expect(retry.reset).toEqual([capsKey]);
    expect(
      requests
        .filter(({ method }) => method === "GET")
        .map(({ path, auth }) => `${path}:${auth}`),
    ).toEqual([
      "/p/project-fixture/v1/event-bus:Bearer test",
      "/p/project-fixture/v1/event-bus:Bearer second-secret",
      "/other/v1/event-bus:Bearer second-secret",
    ]);
    expect(nonBusRequests(requests)).toEqual([]);
  });

  it("resets endpoint-bound state when lspUrl changes without a port change", () => {
    const store = setUpStore({
      config: {
        apiKey: "test",
        lspPort: 8001,
        themeProps: {},
        host: "vscode",
        lspUrl: "http://127.0.0.1:8001",
      },
      sidebar: {
        subscriptionId: "test-sidebar",
        lspPort: 8001,
        sections: {
          workspace: { status: "ready", error: null },
          chats: { status: "ready", error: null },
          tasks: { status: "ready", error: null },
          buddy: { status: "ready", error: null },
        },
      },
    });

    store.dispatch(
      updateConfig({ lspUrl: "http://127.0.0.1:8002", lspPort: 8001 }),
    );

    expect(store.getState().sidebar.subscriptionId).toBeNull();
    expect(store.getState().sidebar.lspPort).toBe(8001);
    expect(store.getState().sidebar.sections).toMatchObject({
      workspace: { status: "loading" },
      chats: { status: "loading" },
      tasks: { status: "loading" },
      buddy: { status: "loading" },
    });
  });

  const endpointConfigCases = [
    ["host", { host: "jetbrains" as const }],
    ["dev", { dev: true }],
    ["engineServed", { engineServed: true }],
    ["lspPort", { lspPort: 8002 }],
  ] as const;

  it.each(endpointConfigCases)(
    "resets endpoint-bound state when %s changes",
    (_name, patch) => {
      const store = setUpStore({
        config: {
          apiKey: "test",
          lspPort: 8001,
          themeProps: {},
          host: "vscode",
          lspUrl: "http://127.0.0.1:8001",
        },
        sidebar: {
          subscriptionId: "test-sidebar",
          lspPort: 8001,
          sections: {
            workspace: { status: "ready", error: null },
            chats: { status: "ready", error: null },
            tasks: { status: "ready", error: null },
            buddy: { status: "ready", error: null },
          },
        },
      });

      store.dispatch(updateConfig(patch));

      expect(store.getState().sidebar.subscriptionId).toBeNull();
      expect(store.getState().sidebar.sections).toMatchObject({
        workspace: { status: "loading" },
        chats: { status: "loading" },
        tasks: { status: "loading" },
        buddy: { status: "loading" },
      });
    },
  );
});
