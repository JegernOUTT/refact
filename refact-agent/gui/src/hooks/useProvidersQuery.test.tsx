import type { act as DomAct } from "react-dom/test-utils";
import { act as rtlAct } from "@testing-library/react";
import { cleanup, renderHook, waitFor } from "@testing-library/react";
import type { PropsWithChildren } from "react";
import { Provider } from "react-redux";
import { afterEach, describe, expect, it } from "vitest";
import { catalogEventBus } from "../__fixtures__/catalogEventBus";
import { setUpStore, type AppStore } from "../app/store";
import { startEventBus, stopEventBus } from "../services/refact/eventBus/store";
import { useProviderBootstrapState } from "./useProvidersQuery";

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

describe("provider bootstrap retry", () => {
  it("recovers an unavailable caps projection by resetting caps, catalog and readiness on the existing bus", async () => {
    const bus = catalogEventBus();
    const { wrapper, start } = createWrapper();
    const { result } = renderHook(useProviderBootstrapState, { wrapper });
    start();
    await waitFor(() => expect(result.current.status).toBe("ready"));
    await act(async () => {
      await Promise.resolve();
      bus.update("catalog.caps", { code: "unavailable" }, "unavailable");
    });
    await waitFor(() => expect(result.current.status).toBe("provider_error"));
    act(() => result.current.retry());
    expect(result.current.isRetrying).toBe(true);
    await waitFor(() => expect(result.current.status).toBe("ready"));
    expect(result.current.isRetrying).toBe(false);
    expect(
      bus.controls
        .at(-1)
        ?.reset?.map(({ topic }) => topic)
        .sort(),
    ).toEqual(["catalog.caps", "provider.catalog", "provider.readiness"]);
    expect(bus.opens).toHaveLength(1);
  });
});
