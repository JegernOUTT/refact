import React from "react";
import { act } from "react-dom/test-utils";
import { Provider } from "react-redux";
import { afterEach, describe, expect, it, vi } from "vitest";

import { STUB_CAPS_RESPONSE } from "../__fixtures__/caps";
import { catalogEventBus } from "../__fixtures__/catalogEventBus";
import { setUpStore, type AppStore } from "../app/store";
import { updateConfig } from "../features/Config/configSlice";
import { setBackendStatus } from "../features/Connection";
import { LoginPage } from "../features/Login";
import { useGetConfiguredProvidersQuery } from "../hooks/useProvidersQuery";
import {
  providerCatalogInterest,
  selectProviderCatalog,
  type ProviderListItem,
} from "../services/refact";
import { topicKeyId } from "../services/refact/eventBus/protocol";
import {
  busProjectionReceived,
  eventBusSlice,
  selectBusProjection,
  startEventBus,
  stopEventBus,
} from "../services/refact/eventBus/store";
import {
  cleanup,
  render,
  renderHook,
  screen,
  waitFor,
} from "../utils/test-utils";

const inactiveProvider: ProviderListItem = {
  name: "openai",
  base_provider: "openai",
  display_name: "OpenAI",
  enabled: true,
  readonly: false,
  has_credentials: true,
  status: "configured",
  model_count: 1,
};
const ready = { state: "ready", instance_id: "worker-fixture" };
const stores: AppStore[] = [];

function createStore(host: "web" | "vscode" = "vscode") {
  const store = setUpStore({
    config: {
      apiKey: "test",
      lspPort: 8001,
      themeProps: {},
      host,
      ...(host === "web" ? { lspUrl: "http://127.0.0.1:8001" } : {}),
    },
  });
  stores.push(store);
  return store;
}

function renderLoginPage(store = createStore()) {
  return { ...render(<LoginPage />, { store }), store };
}

function startBus(store: AppStore) {
  act(() => {
    store.dispatch(startEventBus());
  });
}

function seedStaleProviders(store: AppStore) {
  const scope = { kind: "project" as const, project_id: "project-fixture" };
  store.dispatch(
    eventBusSlice.actions.helloReceived({
      kind: "worker",
      instance_id: "worker-fixture",
      project_id: scope.project_id,
    }),
  );
  store.dispatch(
    busProjectionReceived({
      id: topicKeyId({ topic: "provider.catalog", scope }),
      projection: {
        ready: true,
        frame: {
          v: 1,
          topic: "provider.catalog",
          scope,
          epoch: "stale",
          seq: "0",
          subscription_revision: 1,
          type: "snapshot",
          payload: { providers: [inactiveProvider] },
        },
      },
    }),
  );
  const { result } = renderHook(() => useGetConfiguredProvidersQuery(), {
    wrapper: ({ children }: { children: React.ReactNode }) => (
      <Provider store={store}>{children}</Provider>
    ),
  });
  expect(result.current.data?.providers).toEqual([
    expect.objectContaining({ name: "openai", status: "configured" }),
  ]);
}

function renderWithStalePlugin(
  connectionStatus: "starting" | "installing" | "failed",
) {
  const store = createStore();
  store.dispatch(
    updateConfig({
      lspUrl: "http://127.0.0.1:8001",
      browserUrl: "http://127.0.0.1:8001",
      backendReady: false,
      connectionStatus,
    }),
  );
  store.dispatch(setBackendStatus({ status: "online" }));
  seedStaleProviders(store);
  return renderLoginPage(store);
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

const heading = (name: string) => screen.queryByRole("heading", { name });

afterEach(() => {
  cleanup();
  for (const store of stores.splice(0)) store.dispatch(stopEventBus());
  vi.useRealTimers();
});

describe("provider bootstrap gate", () => {
  it("shows connecting state instead of provider setup while backend status is unknown", () => {
    const { store } = renderLoginPage();

    store.dispatch(setBackendStatus({ status: "unknown" }));

    expect(
      screen.getByRole("heading", { name: "Connecting to Refact" }),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("heading", { name: "Set Up Providers" }),
    ).not.toBeInTheDocument();
  });

  it("shows connection problem instead of provider setup while backend is offline", async () => {
    const { store } = renderLoginPage();

    store.dispatch(setBackendStatus({ status: "offline" }));

    expect(
      await screen.findByRole("heading", { name: "Connection Problem" }),
    ).toBeInTheDocument();
    expect(screen.getAllByText(/not reachable/i)).toHaveLength(1);
    expect(screen.getAllByRole("heading")).toHaveLength(1);
    expect(
      screen.queryByRole("heading", { name: "Set Up Providers" }),
    ).not.toBeInTheDocument();
  });

  it("shows loading state instead of provider setup until providers and caps are both pushed", async () => {
    const bus = catalogEventBus({
      "provider.catalog": { providers: [inactiveProvider] },
      "provider.readiness": { providers: [inactiveProvider] },
      "catalog.caps": capsSnapshot(null),
    });
    const { store } = renderLoginPage(createStore("web"));
    startBus(store);
    await waitFor(() =>
      expect(store.getState().connection.backendStatus).toBe("online"),
    );

    expect(
      await screen.findByRole("heading", { name: "Loading Providers" }),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("heading", { name: "Set Up Providers" }),
    ).not.toBeInTheDocument();

    act(() => {
      bus.update("catalog.caps", capsChange(STUB_CAPS_RESPONSE));
    });

    expect(
      await screen.findByRole("heading", { name: "Set Up Providers" }),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("heading", { name: "Loading Providers" }),
    ).not.toBeInTheDocument();
  });

  it("shows provider setup only after providers resolve with no active provider", async () => {
    const bus = catalogEventBus({
      "provider.catalog": { providers: [inactiveProvider] },
      "provider.readiness": { providers: [inactiveProvider] },
    });
    const { store } = renderLoginPage(createStore("web"));
    expect(
      screen.queryByRole("heading", { name: "Set Up Providers" }),
    ).not.toBeInTheDocument();

    startBus(store);

    expect(
      await screen.findByRole("heading", { name: "Set Up Providers" }),
    ).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /OpenAI/i })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Continue" })).toBeDisabled();
    expect(bus.opens).toHaveLength(1);
    expect(bus.controls).toHaveLength(1);
  });

  it("hides provider setup while the worker reports offline and restores it on recovery without resubscribing", async () => {
    const bus = catalogEventBus({
      "provider.catalog": { providers: [inactiveProvider] },
      "provider.readiness": { providers: [inactiveProvider] },
    });
    const { store } = renderLoginPage(createStore("web"));
    startBus(store);
    expect(
      await screen.findByRole("heading", { name: "Set Up Providers" }),
    ).toBeInTheDocument();

    act(() => {
      bus.update("worker.health", { state: "offline", instance_id: null });
    });

    expect(
      await screen.findByRole("heading", { name: "Connection Problem" }),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("heading", { name: "Set Up Providers" }),
    ).not.toBeInTheDocument();

    act(() => {
      bus.update("worker.health", ready);
    });

    expect(
      await screen.findByRole("heading", { name: "Set Up Providers" }),
    ).toBeInTheDocument();
    expect(bus.opens).toHaveLength(1);
    expect(bus.controls).toHaveLength(1);
  });

  it("hides provider setup off-line without treating its retained projection as a key error", async () => {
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
      "provider.catalog": { providers: [inactiveProvider] },
      "provider.readiness": { providers: [inactiveProvider] },
    });
    const { store } = renderLoginPage(createStore("web"));
    startBus(store);
    await vi.waitFor(() =>
      expect(
        screen.getByRole("heading", { name: "Set Up Providers" }),
      ).toBeInTheDocument(),
    );
    expect(selectProviderCatalog(store.getState())?.providers).toHaveLength(1);

    await advanceUntil(() => heading("Connection Problem") !== null, 44_000);

    expect(
      screen.getByRole("heading", { name: "Connection Problem" }),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("heading", { name: "Set Up Providers" }),
    ).not.toBeInTheDocument();
    expect(selectProviderCatalog(store.getState())?.providers).toBeUndefined();
    expect(
      selectBusProjection(store.getState(), providerCatalogInterest),
    ).toEqual({ providers: [inactiveProvider] });

    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    await vi.waitFor(() =>
      expect(
        screen.getByRole("heading", { name: "Set Up Providers" }),
      ).toBeInTheDocument(),
    );
    expect(bus.opens).toHaveLength(2);
  });

  it("does not show provider setup from stale data while plugin backend is not ready", async () => {
    renderWithStalePlugin("starting");

    expect(
      await screen.findByRole("heading", { name: "Connecting to Refact" }),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("heading", { name: "Set Up Providers" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: /OpenAI/i }),
    ).not.toBeInTheDocument();
  });

  it("shows setup copy instead of connection problem while plugin backend is installing", async () => {
    renderWithStalePlugin("installing");

    expect(
      await screen.findByRole("heading", { name: "Setting up Refact" }),
    ).toBeInTheDocument();
    expect(
      screen.getAllByText("Downloading the local engine (first run only)…"),
    ).toHaveLength(1);
    expect(
      screen.queryByRole("heading", { name: "Connection Problem" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("heading", { name: "Set Up Providers" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: /OpenAI/i }),
    ).not.toBeInTheDocument();
  });

  it("shows connection problem from stale provider data when plugin backend failed", async () => {
    renderWithStalePlugin("failed");

    expect(
      await screen.findByRole("heading", { name: "Connection Problem" }),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("heading", { name: "Set Up Providers" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: /OpenAI/i }),
    ).not.toBeInTheDocument();
  });
});
