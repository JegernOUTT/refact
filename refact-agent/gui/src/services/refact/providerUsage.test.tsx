import type { act as DomAct } from "react-dom/test-utils";
import { act as rtlAct } from "@testing-library/react";
import type { PropsWithChildren } from "react";
import { cleanup, renderHook, waitFor } from "@testing-library/react";
import { Provider } from "react-redux";
import { http, HttpResponse } from "msw";
import { afterEach, describe, expect, it, vi } from "vitest";
import { catalogEventBus } from "../../__fixtures__/catalogEventBus";
import { setUpStore, type AppStore } from "../../app/store";
import { setApiKey } from "../../features/Config/configSlice";
import { server } from "../../utils/mockServer";
import { startEventBus, stopEventBus } from "./eventBus/store";
import { useProviderUsage } from "./providerUsage";
import type { ProviderQuotaSnapshot } from "./providers";

const act = rtlAct as typeof DomAct;

const activeStores: AppStore[] = [];
const quota = (
  providerName: string,
  plan = "Basic",
  revision = 1,
): ProviderQuotaSnapshot => ({
  provider_name: providerName,
  base_provider: "openai_codex",
  plan,
  revision,
  source: "openai_codex",
  available: true,
  stale: false,
  fetched_at: "2026-11-20T00:00:00Z",
  windows: [],
  facts: [],
});
const projection = (...quotas: ProviderQuotaSnapshot[]) => ({
  quotas,
  truncated: false,
});

function usageBus(...quotas: ProviderQuotaSnapshot[]) {
  return catalogEventBus({
    "provider.quota": projection(...quotas),
    "provider.catalog": {
      providers: quotas.map(({ provider_name, base_provider, revision }) => ({
        name: provider_name,
        display_name: provider_name,
        base_provider,
        revision,
        enabled: true,
        readonly: false,
        has_credentials: true,
        status: "connected",
        model_count: 1,
      })),
    },
  });
}

function setup() {
  const store = setUpStore({
    config: {
      host: "web",
      lspUrl: "http://127.0.0.1:8137",
      lspPort: 8137,
      apiKey: "first",
      themeProps: {},
    },
  });
  activeStores.push(store);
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

function hold() {
  let release!: () => void;
  const promise = new Promise<void>((resolve) => {
    release = resolve;
  });
  return { promise, release };
}

afterEach(() => {
  for (const store of activeStores.splice(0)) store.dispatch(stopEventBus());
  cleanup();
  vi.useRealTimers();
});

describe("useProviderUsage", () => {
  it("shares in-flight commands and leaves the projection unchanged until a bus observation arrives", async () => {
    const bus = usageBus(quota("account-a"));
    const held = hold();
    const requests: unknown[] = [];
    const legacy = vi.fn(() => HttpResponse.json({}));
    server.use(
      http.get("*/v1/providers/account-a/quota", legacy),
      http.post("*/v1/providers/quotas/refresh", async ({ request }) => {
        requests.push(await request.json());
        if (requests.length > 1)
          return HttpResponse.json({ accepted: true }, { status: 202 });
        await held.promise;
        return new HttpResponse(null, { status: 503 });
      }),
    );
    const { wrapper, start } = setup();
    const one = renderHook(() => useProviderUsage("account-a"), { wrapper });
    const two = renderHook(() => useProviderUsage("account-a"), { wrapper });
    start();
    await waitFor(() =>
      expect(one.result.current.data?.quota.plan).toBe("Basic"),
    );
    expect(two.result.current.data?.quota.plan).toBe("Basic");
    act(() => {
      one.result.current.onRefresh?.();
      two.result.current.onRefresh?.();
    });
    await waitFor(() =>
      expect(requests).toEqual([{ provider_name: "account-a" }]),
    );
    expect(two.result.current.isFetching).toBe(true);
    held.release();
    await waitFor(() => expect(two.result.current.isError).toBe(true));
    expect(two.result.current.data?.quota.plan).toBe("Basic");
    act(() => one.result.current.onRefresh?.());
    await waitFor(() => expect(one.result.current.isFetching).toBe(false));
    expect(requests).toHaveLength(2);
    expect(one.result.current.data?.quota.plan).toBe("Basic");
    await act(async () => {
      await Promise.resolve();
      bus.update("provider.quota", projection(quota("account-a", "Pro")));
    });
    await waitFor(() =>
      expect(one.result.current.data?.quota.plan).toBe("Pro"),
    );
    expect(two.result.current.data?.quota.plan).toBe("Pro");
    expect(legacy).not.toHaveBeenCalled();
    expect(bus.opens).toHaveLength(1);
    expect(bus.controls).toHaveLength(1);
  });

  it("selects only the requested provider and clears a revoked projection", async () => {
    const bus = usageBus(quota("account-a", "A"), quota("account-b", "B"));
    const { wrapper, start } = setup();
    const { result, rerender } = renderHook(
      (name: string) => useProviderUsage(name),
      { wrapper, initialProps: "account-a" },
    );
    start();
    await waitFor(() => expect(result.current.data?.quota.plan).toBe("A"));
    rerender("account-b");
    expect(result.current.data?.quota.plan).toBe("B");
    rerender("unknown");
    expect(result.current.data).toBeUndefined();
    rerender("account-b");
    await act(async () => {
      await Promise.resolve();
      bus.update(
        "provider.quota",
        projection(quota("account-b", "Wrong revision", 2)),
      );
    });
    await waitFor(() => expect(result.current.data).toBeUndefined());
    await act(async () => {
      await Promise.resolve();
      bus.update(
        "provider.quota",
        projection(quota("account-b", "B refreshed")),
      );
    });
    await waitFor(() =>
      expect(result.current.data?.quota.plan).toBe("B refreshed"),
    );
    await act(async () => {
      await Promise.resolve();
      bus.update("provider.quota", { code: "unavailable" }, "unavailable");
    });
    await waitFor(() => expect(result.current.isError).toBe(true));
    expect(result.current.data).toBeUndefined();
    expect(bus.opens).toHaveLength(1);
    expect(bus.controls).toHaveLength(1);
  });

  it("does not reuse previous credentials' projection or show their late command failure", async () => {
    const first = usageBus(quota("account-a", "First credential"));
    const oldRefresh = hold();
    const refresh = vi.fn(async ({ request }: { request: Request }) => {
      expect(request.headers.get("Authorization")).toBe("Bearer first");
      await oldRefresh.promise;
      return new HttpResponse(null, { status: 403 });
    });
    server.use(http.post("*/v1/providers/quotas/refresh", refresh));
    const { wrapper, store, start } = setup();
    const { result } = renderHook(() => useProviderUsage("account-a"), {
      wrapper,
    });
    start();
    await waitFor(() =>
      expect(result.current.data?.quota.plan).toBe("First credential"),
    );
    act(() => result.current.onRefresh?.());
    await waitFor(() => expect(refresh).toHaveBeenCalledOnce());
    const second = usageBus(quota("account-a", "Second credential", 2));
    act(() => {
      store.dispatch(setApiKey("second"));
    });
    expect(result.current.data).toBeUndefined();
    await waitFor(() =>
      expect(result.current.data?.quota.plan).toBe("Second credential"),
    );
    await act(async () => {
      await Promise.resolve();
      oldRefresh.release();
    });
    expect(result.current.data?.quota.plan).toBe("Second credential");
    expect(result.current.isError).toBe(false);
    expect(first.opens).toHaveLength(1);
    expect(second.opens).toHaveLength(1);
  });
});
