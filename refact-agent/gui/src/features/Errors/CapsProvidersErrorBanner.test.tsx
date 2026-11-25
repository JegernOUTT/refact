import { afterEach, describe, expect, it, vi } from "vitest";

import type { act as DomAct } from "react-dom/test-utils";
import { act as rtlAct } from "@testing-library/react";
import { catalogEventBus } from "../../__fixtures__/catalogEventBus";
import {
  startEventBus,
  stopEventBus,
} from "../../services/refact/eventBus/store";
import { setUpStore, type AppStore } from "../../app/store";
import { updateConfig } from "../Config/configSlice";
import { setBackendStatus } from "../Connection";
import { useProviderBootstrapState } from "../../hooks";
import type { ProviderListItem } from "../../services/refact";
import { render, screen, waitFor } from "../../utils/test-utils";
import { CapsProvidersErrorBanner } from "./CapsProvidersErrorBanner";
import { setError } from "./errorsSlice";

const act = rtlAct as typeof DomAct;

const activeProvider: ProviderListItem = {
  name: "openai",
  base_provider: "openai",
  display_name: "OpenAI",
  enabled: true,
  readonly: false,
  has_credentials: true,
  status: "active",
  model_count: 1,
};

const Harness = () => {
  const { retry, isRetrying, capsQuery, providersQuery } =
    useProviderBootstrapState();
  return (
    <CapsProvidersErrorBanner
      onRetry={retry}
      isRetrying={isRetrying}
      capsError={capsQuery.error}
      providerError={providersQuery.error}
    />
  );
};

const stores: AppStore[] = [];
afterEach(() => {
  for (const store of stores.splice(0)) store.dispatch(stopEventBus());
  vi.useRealTimers();
});
const capsUnavailable = {
  schema_version: 1,
  sections: { caps: { status: "unavailable" } },
};
function renderBanner(unavailable = true) {
  const bus = catalogEventBus({
    "provider.catalog": { providers: [activeProvider] },
    "provider.readiness": { providers: [activeProvider] },
    ...(unavailable && { "catalog.caps": capsUnavailable }),
  });
  const store = setUpStore({
    config: {
      apiKey: "test",
      lspPort: 8001,
      themeProps: {},
      host: "web",
      lspUrl: "http://127.0.0.1:8001",
    },
  });
  store.dispatch(
    updateConfig({ backendReady: true, connectionStatus: "ready" }),
  );
  store.dispatch(setBackendStatus({ status: "online" }));
  const rendered = render(<Harness />, { store });
  stores.push(store);
  act(() => {
    store.dispatch(startEventBus());
  });
  return { ...rendered, store, bus };
}

describe("CapsProvidersErrorBanner", () => {
  it("surfaces a post-boot caps failure exactly once with a Retry", async () => {
    renderBanner();

    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent("Model capabilities could not be loaded.");
    expect(screen.getAllByRole("alert")).toHaveLength(1);
    expect(screen.getByRole("button", { name: "Retry" })).toBeEnabled();
  });

  it("re-issues caps and providers on Retry and clears on success", async () => {
    const { user, store, bus } = renderBanner(false);
    await waitFor(() =>
      expect(
        bus.controls
          .flatMap(({ replace }) => replace ?? [])
          .map(({ topic }) => topic),
      ).toContain("catalog.caps"),
    );
    await act(async () => {
      await Promise.resolve();
      bus.update("catalog.caps", { code: "unavailable" }, "unavailable");
    });
    const retryButton = await screen.findByRole("button", { name: "Retry" });

    await user.click(retryButton);

    await waitFor(() => {
      expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    });
    expect(
      bus.controls
        .at(-1)
        ?.reset?.map(({ topic }) => topic)
        .sort(),
    ).toEqual(["catalog.caps", "provider.catalog", "provider.readiness"]);
    expect(bus.opens).toHaveLength(1);
    expect(store.getState().error.capsProviders.message).toBeNull();
  });

  it("stays dismissed once the user dismisses it", async () => {
    const { user } = renderBanner();

    await user.click(await screen.findByRole("button", { name: "Dismiss" }));

    await waitFor(() => {
      expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    });
  });

  it("dismisses the banner without dropping a stored route error", async () => {
    const { user, store } = renderBanner();

    await screen.findByRole("alert");
    store.dispatch(setError("deleting integrations."));

    await user.click(screen.getByRole("button", { name: "Dismiss" }));

    await waitFor(() => {
      expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    });
    expect(store.getState().error.message).toBe("deleting integrations.");
  });

  it("keeps a route error out of the banner while a caps failure is stored", async () => {
    const { store } = renderBanner();

    await screen.findByRole("alert");
    store.dispatch(setError("deleting integrations."));

    await waitFor(() => {
      expect(store.getState().error.message).toBe("deleting integrations.");
    });
    expect(store.getState().error.capsProviders.message).toBeNull();
    expect(screen.getByRole("alert")).toHaveTextContent(
      "Model capabilities could not be loaded.",
    );
    expect(screen.getAllByRole("alert")).toHaveLength(1);
  });

  it("ignores errors that belong to a route-local surface", async () => {
    const { store } = renderBanner(false);
    await waitFor(() =>
      expect(store.getState().connection.backendStatus).toBe("online"),
    );
    store.dispatch(setError("deleting integrations."));

    await waitFor(() => {
      expect(store.getState().error.message).toBe("deleting integrations.");
    });
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });
});
