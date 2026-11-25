import type { act as DomAct } from "react-dom/test-utils";
import { act as rtlAct } from "@testing-library/react";
import { cleanup, renderHook, waitFor } from "@testing-library/react";
import type { PropsWithChildren } from "react";
import { Provider } from "react-redux";
import { afterEach, describe, expect, it } from "vitest";
import { useOpenRouterAccount } from "../services/refact/providerUsage";
import { catalogEventBus } from "../__fixtures__/catalogEventBus";
import { setUpStore, type AppStore } from "../app/store";
import { startEventBus, stopEventBus } from "../services/refact/eventBus/store";
import { useGetConfiguredProvidersQuery } from "../hooks/useProvidersQuery";
import { selectProviderCatalog } from "../services/refact/providers";

const act = rtlAct as typeof DomAct;

const stores: AppStore[] = [];
function createWrapper() {
  const store = setUpStore({
    config: {
      host: "web",
      lspUrl: "https://catalog.example/refact/v1/ping?obsolete=1",
      lspPort: 0,
      themeProps: {},
    },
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

afterEach(() => {
  for (const store of stores.splice(0)) store.dispatch(stopEventBus());
  cleanup();
});

describe("provider catalog", () => {
  it("uses the sanitized remote bus URL and reads active providers directly from the bus state", async () => {
    const bus = catalogEventBus();
    const { store, wrapper, start } = createWrapper();
    const { result } = renderHook(useGetConfiguredProvidersQuery, { wrapper });
    expect(result.current.isLoading).toBe(true);
    start();
    await waitFor(() =>
      expect(result.current.data?.providers[0].status).toBe("active"),
    );
    await waitFor(() =>
      expect(selectProviderCatalog(store.getState())).toEqual(
        result.current.data,
      ),
    );
    expect(bus.opens).toEqual(["https://catalog.example/refact/v1/event-bus"]);
    await act(async () => {
      await Promise.resolve();
      bus.update("provider.catalog", { providers: [] });
    });
    await waitFor(() => expect(result.current.data?.providers).toEqual([]));
    expect(bus.controls).toHaveLength(1);
  });
});

describe("OpenRouter account projection", () => {
  it("hides observations when the matching instance revision is replaced", async () => {
    const provider = {
      name: "openrouter_work",
      base_provider: "openrouter",
      display_name: "OpenRouter Work",
      enabled: true,
      readonly: false,
      has_credentials: true,
      status: "active",
      model_count: 1,
      revision: 1,
    };
    const observation = {
      provider_name: provider.name,
      base_provider: provider.base_provider,
      revision: provider.revision,
      available: true,
      source: "openrouter",
      stale: false,
      observed_at: new Date().toISOString(),
      stale_after: new Date(Date.now() + 60_000).toISOString(),
      windows: [{ id: "credits", remaining: 42 }],
    };
    const bus = catalogEventBus({
      "provider.catalog": { providers: [provider] },
      "provider.account": { providers: [observation] },
    });
    const { wrapper, start } = createWrapper();
    const { result } = renderHook(() => useOpenRouterAccount(provider.name), {
      wrapper,
    });
    start();
    await waitFor(() =>
      expect(result.current?.windows?.[0].remaining).toBe(42),
    );
    await act(async () => {
      await Promise.resolve();
      bus.update("provider.catalog", {
        providers: [{ ...provider, revision: 2 }],
      });
    });
    await waitFor(() => expect(result.current).toBeUndefined());
    await act(async () => {
      await Promise.resolve();
      bus.update("provider.account", {
        providers: [
          {
            ...observation,
            revision: 2,
            windows: [{ id: "credits", remaining: 1 }],
          },
        ],
      });
    });
    await waitFor(() => expect(result.current?.windows?.[0].remaining).toBe(1));
    expect(bus.opens).toHaveLength(1);
  });
});
