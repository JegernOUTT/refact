import React from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { act } from "react-dom/test-utils";
import { cleanup, renderHook, waitFor } from "@testing-library/react";
import { Provider } from "react-redux";
import { http, HttpResponse } from "msw";

import { catalogEventBus } from "../__fixtures__/catalogEventBus";
import { setUpStore, type AppStore } from "../app/store";
import { STUB_CAPS_RESPONSE } from "../__fixtures__/caps";
import { useGetCapsQuery } from "../hooks/useGetCapsQuery";
import { capsApi } from "../services/refact";
import { startEventBus, stopEventBus } from "../services/refact/eventBus/store";
import {
  topicKeyId,
  type TopicKey,
} from "../services/refact/eventBus/protocol";
import { server } from "../utils/mockServer";
import { setBackendStatus } from "../features/Connection";
import { getErrorMessage } from "../features/Errors/errorsSlice";
import { sidebarSubscriptionStarted } from "../features/Sidebar/sidebarSlice";
import * as buddyErrors from "../features/Buddy/reportBuddyFrontendError";

const capsKey: TopicKey = {
  topic: "catalog.caps",
  scope: { kind: "project", project_id: "project-fixture" },
};
const ready = { state: "ready", instance_id: "worker-fixture" };
const stores: AppStore[] = [];

function createStartupStore() {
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

function retiredRouteHits() {
  const hits: string[] = [];
  const retired = (path: string) =>
    http.get(`*/v1/${path}`, () => {
      hits.push(path);
      return HttpResponse.json({});
    });
  server.use(retired("ping"), retired("caps"));
  return hits;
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
const backendStatus = (store: AppStore) =>
  store.getState().connection.backendStatus;

afterEach(() => {
  cleanup();
  for (const store of stores.splice(0)) store.dispatch(stopEventBus());
  vi.restoreAllMocks();
});

describe("backend startup", () => {
  it("subscribes to caps and health on one bus connection without a ping and goes online on pushed readiness", async () => {
    const bus = catalogEventBus();
    const hits = retiredRouteHits();
    const { store, wrapper } = createStartupStore();
    expect(backendStatus(store)).toBe("unknown");

    const { result } = renderHook(() => useGetCapsQuery(), { wrapper });
    startBus(store);

    await waitFor(() => expect(result.current.isSuccess).toBe(true));
    await waitFor(() => expect(backendStatus(store)).toBe("online"));
    expect(bus.opens).toHaveLength(1);
    expect(bus.controls).toHaveLength(1);
    expect(bus.controls[0].replace?.map(({ topic }) => topic).sort()).toEqual([
      "catalog.caps",
      "worker.health",
    ]);
    expect(hits).toEqual([]);
  });

  it("keeps an early caps result when the backend turns online", async () => {
    catalogEventBus({ "catalog.caps": capsSnapshot(STUB_CAPS_RESPONSE) });
    const hits = retiredRouteHits();
    const { store } = createStartupStore();
    startBus(store);

    const query = store.dispatch(capsApi.endpoints.getCaps.initiate(undefined));
    const early = await query;
    expect(early.data).toMatchObject({ chat_default_model: "gpt-4o" });
    store.dispatch(setBackendStatus({ status: "online" }));

    const cached = capsApi.endpoints.getCaps.select(undefined)(
      store.getState(),
    ).data;
    expect(cached).toEqual(early.data);
    expect(cached).not.toHaveProperty("endpoint_template");
    expect(hits).toEqual([]);
    query.unsubscribe();
  });

  it("keeps serving pushed caps through an offline flap and applies later pushes without refetching", async () => {
    const bus = catalogEventBus({
      "catalog.caps": capsSnapshot(STUB_CAPS_RESPONSE),
    });
    const hits = retiredRouteHits();
    const { store, wrapper } = createStartupStore();
    const { result } = renderHook(() => useGetCapsQuery(), { wrapper });
    startBus(store);
    await waitFor(() => expect(result.current.isSuccess).toBe(true));
    await waitFor(() => expect(backendStatus(store)).toBe("online"));

    act(() => {
      bus.update("worker.health", { state: "offline", instance_id: null });
    });
    await waitFor(() => expect(backendStatus(store)).toBe("offline"));
    act(() => {
      bus.update("worker.health", ready);
    });
    await waitFor(() => expect(backendStatus(store)).toBe("online"));
    expect(result.current.data?.chat_default_model).toBe("gpt-4o");

    act(() => {
      bus.update(
        "catalog.caps",
        capsChange({ ...STUB_CAPS_RESPONSE, chat_default_model: "restarted" }),
      );
    });
    await waitFor(() =>
      expect(result.current.data?.chat_default_model).toBe("restarted"),
    );
    expect(bus.opens).toHaveLength(1);
    expect(bus.controls).toHaveLength(1);
    expect(hits).toEqual([]);
  });

  it("does not raise a caps error while metadata is pending", async () => {
    const report = vi
      .spyOn(buddyErrors, "reportBuddyFrontendError")
      .mockResolvedValue(undefined);
    const bus = catalogEventBus({
      "worker.health": { state: "starting", instance_id: null },
      "catalog.caps": capsSnapshot(null),
    });
    const { store, wrapper } = createStartupStore();
    const { result } = renderHook(() => useGetCapsQuery(), { wrapper });
    expect(result.current.isLoading).toBe(true);
    expect(backendStatus(store)).toBe("unknown");
    expect(getErrorMessage(store.getState())).toBeNull();
    expect(report).not.toHaveBeenCalled();

    startBus(store);
    await waitFor(() =>
      expect(
        store.getState().eventBus.byKey[topicKeyId(capsKey)]?.frame,
      ).toBeDefined(),
    );
    expect(result.current.isLoading).toBe(true);
    expect(result.current.isError).toBe(false);
    expect(backendStatus(store)).toBe("unknown");
    expect(getErrorMessage(store.getState())).toBeNull();
    expect(report).not.toHaveBeenCalled();

    act(() => {
      bus.update("worker.health", ready);
      bus.update("catalog.caps", capsChange(STUB_CAPS_RESPONSE));
    });
    await waitFor(() => expect(result.current.isSuccess).toBe(true));
    await waitFor(() => expect(backendStatus(store)).toBe("online"));
    expect(getErrorMessage(store.getState())).toBeNull();
    expect(report).not.toHaveBeenCalled();
  });

  it("does not treat a started sidebar subscription as the engine being online", () => {
    const { store } = createStartupStore();

    store.dispatch(
      sidebarSubscriptionStarted({ subscriptionId: "s-1", lspPort: 8001 }),
    );

    expect(backendStatus(store)).toBe("unknown");
  });
});
