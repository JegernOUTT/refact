import React from "react";
import { Provider } from "react-redux";
import { cleanup, renderHook, waitFor } from "@testing-library/react";
import { act } from "react-dom/test-utils";
import { afterEach, describe, expect, it, vi } from "vitest";

import { catalogEventBus } from "../__fixtures__/catalogEventBus";
import { setUpStore, type AppStore } from "../app/store";
import { useGetPing } from "../hooks/useGetPing";
import { startEventBus, stopEventBus } from "../services/refact/eventBus/store";
import {
  topicKeyId,
  type TopicKey,
} from "../services/refact/eventBus/protocol";
import { server } from "../utils/mockServer";

const healthKey: TopicKey = {
  topic: "worker.health",
  scope: { kind: "project", project_id: "project-fixture" },
};
const ready = { state: "ready", instance_id: "worker-fixture" };
const stores: AppStore[] = [];

function createWrapper() {
  const store = setUpStore({
    config: {
      apiKey: "test",
      lspPort: 0,
      themeProps: {},
      host: "web",
      lspUrl: "http://127.0.0.1:8313",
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
  const requests: string[] = [];
  server.events.on("request:start", ({ request }) => {
    requests.push(`${request.method} ${new URL(request.url).pathname}`);
  });
  return requests;
}

const nonBusRequests = (requests: string[]) =>
  requests.filter((request) => !/\/v1\/event-bus(\/control)?$/.test(request));

const backendStatus = (store: AppStore) =>
  store.getState().connection.backendStatus;

function useFakeClock() {
  vi.useFakeTimers({
    toFake: [
      "setTimeout",
      "clearTimeout",
      "setInterval",
      "clearInterval",
      "Date",
    ],
  });
}

async function advanceUntil(done: () => boolean, leadMs: number) {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(leadMs);
  });
  for (let waited = 0; !done() && waited < 5_000; waited += 100) {
    await act(async () => {
      await vi.advanceTimersByTimeAsync(100);
    });
  }
}

afterEach(() => {
  cleanup();
  for (const store of stores.splice(0)) store.dispatch(stopEventBus());
  server.events.removeAllListeners();
  vi.useRealTimers();
});

describe("useGetPing", () => {
  it("derives the backend status from pushed worker health and never probes the retired ping route", async () => {
    useFakeClock();
    const bus = catalogEventBus();
    const requests = recordRequests();
    const { store, wrapper } = createWrapper();
    const { result } = renderHook(() => useGetPing(), { wrapper });
    expect(backendStatus(store)).toBe("unknown");

    startBus(store);
    await vi.waitFor(() => expect(backendStatus(store)).toBe("online"));
    expect(result.current.data).toEqual(ready);
    expect(bus.controls).toHaveLength(1);
    expect(bus.controls[0].replace?.map(({ topic }) => topic)).toEqual([
      "worker.health",
    ]);

    await act(async () => {
      window.dispatchEvent(new Event("focus"));
      window.dispatchEvent(new Event("online"));
      document.dispatchEvent(new Event("visibilitychange"));
      for (let elapsed = 0; elapsed < 60_000; elapsed += 15_000) {
        await vi.advanceTimersByTimeAsync(15_000);
        bus.heartbeat();
      }
    });
    expect(backendStatus(store)).toBe("online");
    expect(bus.opens).toHaveLength(1);
    expect(bus.controls).toHaveLength(1);
    expect(nonBusRequests(requests)).toEqual([]);
  });

  it("marks the backend offline on pushed offline or draining health and recovers on ready without resubscribing", async () => {
    const bus = catalogEventBus();
    const requests = recordRequests();
    const { store, wrapper } = createWrapper();
    const { result } = renderHook(() => useGetPing(), { wrapper });
    startBus(store);
    await waitFor(() => expect(backendStatus(store)).toBe("online"));

    for (const state of ["offline", "draining"] as const) {
      act(() => {
        bus.update("worker.health", { state, instance_id: null });
      });
      await waitFor(() => expect(backendStatus(store)).toBe("offline"));
      expect(result.current.data).toBeUndefined();
      expect(store.getState().connection.backendError).toBe(
        "Backend connection is unavailable",
      );

      act(() => {
        bus.update("worker.health", ready);
      });
      await waitFor(() => expect(backendStatus(store)).toBe("online"));
      expect(result.current.data).toEqual(ready);
      expect(store.getState().connection.backendError).toBeNull();
    }

    expect(bus.opens).toHaveLength(1);
    expect(bus.controls).toHaveLength(1);
    expect(nonBusRequests(requests)).toEqual([]);
  });

  it("keeps a starting worker unknown instead of offline until it reports ready", async () => {
    const bus = catalogEventBus({
      "worker.health": { state: "starting", instance_id: null },
    });
    const { store, wrapper } = createWrapper();
    const { result } = renderHook(() => useGetPing(), { wrapper });
    startBus(store);
    await waitFor(() =>
      expect(
        store.getState().eventBus.byKey[topicKeyId(healthKey)]?.frame,
      ).toBeDefined(),
    );
    expect(backendStatus(store)).toBe("unknown");
    expect(store.getState().connection.backendError).toBeNull();
    expect(result.current.data).toBeUndefined();
    expect(result.current.isError).toBe(false);

    act(() => {
      bus.update("worker.health", ready);
    });
    await waitFor(() => expect(backendStatus(store)).toBe("online"));
    expect(result.current.data).toEqual(ready);
    expect(bus.controls).toHaveLength(1);
  });

  it("re-snapshots only the worker health topic on an explicit refetch while it is pending", async () => {
    let release!: () => void;
    const held = new Promise<void>((resolve) => {
      release = resolve;
    });
    const bus = catalogEventBus({}, { beforeReset: () => held });
    const requests = recordRequests();
    const { store, wrapper } = createWrapper();
    const { result } = renderHook(() => useGetPing(), { wrapper });
    startBus(store);
    await waitFor(() => expect(backendStatus(store)).toBe("online"));
    expect(result.current.isFetching).toBe(false);

    act(() => {
      result.current.refetch();
      result.current.refetch();
    });
    expect(result.current.isFetching).toBe(true);
    expect(bus.controls).toHaveLength(1);

    release();
    await waitFor(() => expect(result.current.isFetching).toBe(false));
    expect(bus.controls).toHaveLength(2);
    expect(bus.controls[1].replace).toBeUndefined();
    expect(bus.controls[1].reset).toEqual([healthKey]);
    expect(backendStatus(store)).toBe("online");
    expect(bus.opens).toHaveLength(1);
    expect(nonBusRequests(requests)).toEqual([]);
  });

  it("reports offline while the stream is silent past its deadline and online again after it reconnects", async () => {
    useFakeClock();
    const bus = catalogEventBus();
    const requests = recordRequests();
    const { store, wrapper } = createWrapper();
    const { result } = renderHook(() => useGetPing(), { wrapper });
    startBus(store);
    await vi.waitFor(() => expect(backendStatus(store)).toBe("online"));

    await advanceUntil(() => backendStatus(store) === "offline", 44_000);
    expect(backendStatus(store)).toBe("offline");
    expect(result.current.data).toBeUndefined();
    expect(store.getState().connection.backendError).toBe(
      "Backend connection is unavailable",
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    await vi.waitFor(() => expect(backendStatus(store)).toBe("online"));
    expect(result.current.data).toEqual(ready);
    expect(bus.opens).toHaveLength(2);
    expect(nonBusRequests(requests)).toEqual([]);
  });

  it("treats a revoked bus as offline and neither reconnects nor falls back to polling", async () => {
    useFakeClock();
    const bus = catalogEventBus();
    const requests = recordRequests();
    const { store, wrapper } = createWrapper();
    const { result } = renderHook(() => useGetPing(), { wrapper });
    startBus(store);
    await vi.waitFor(() => expect(backendStatus(store)).toBe("online"));

    act(() => {
      bus.revoke();
    });
    await vi.waitFor(() => expect(backendStatus(store)).toBe("offline"));
    expect(result.current.data).toBeUndefined();
    expect(result.current.isError).toBe(false);
    expect(result.current.connection.error?.status).toBe(403);
    expect(store.getState().eventBus.status).toBe("failed");

    await act(async () => {
      await vi.advanceTimersByTimeAsync(120_000);
    });
    expect(backendStatus(store)).toBe("offline");
    expect(bus.opens).toHaveLength(1);
    expect(nonBusRequests(requests)).toEqual([]);
  });
});
