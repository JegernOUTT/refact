import { http, HttpResponse } from "msw";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { activeProvider, inactiveProvider } from "../../__fixtures__/providers";
import { setUpStore, type AppStore } from "../../app/store";
import { catalogEventBus } from "../../__fixtures__/catalogEventBus";
import {
  startEventBus,
  stopEventBus,
} from "../../services/refact/eventBus/store";
import {
  reducer as configReducer,
  updateConfig,
  type ConfigUpdate,
} from "../Config/configSlice";
import { setBackendStatus } from "../Connection";
import type { act as DomAct } from "react-dom/test-utils";
import { act as rtlAct } from "@testing-library/react";
import { render, screen, waitFor } from "../../utils/test-utils";
import { server } from "../../utils/mockServer";
import { LoginPage } from "./LoginPage";

const act = rtlAct as typeof DomAct;

const openStores: AppStore[] = [];
afterEach(() => {
  for (const store of openStores.splice(0)) store.dispatch(stopEventBus());
});

function renderLoginPage(
  config: ConfigUpdate = { backendReady: true, connectionStatus: "ready" },
) {
  const store = setUpStore({
    config: {
      apiKey: "test",
      lspPort: 8001,
      themeProps: {},
      host: config.backendReady === false ? "vscode" : "web",
      lspUrl: "http://127.0.0.1:8001",
    },
  });
  store.dispatch(updateConfig(config));
  store.dispatch(setBackendStatus({ status: "online" }));
  const rendered = render(<LoginPage />, { store });
  if (config.backendReady !== false) {
    openStores.push(store);
    act(() => {
      store.dispatch(startEventBus());
    });
  }
  return { ...rendered, store };
}

beforeEach(() => {
  vi.useRealTimers();
  server.use(
    http.post("*/v1/buddy/diagnostics/collect", () => HttpResponse.json({})),
  );
});

describe("LoginPage provider error recovery", () => {
  it("offers an enabled Retry and no Continue while caps fails", async () => {
    catalogEventBus({
      "provider.catalog": { providers: [inactiveProvider] },
      "provider.readiness": { providers: [inactiveProvider] },
      "catalog.caps": {
        schema_version: 1,
        sections: { caps: { status: "unavailable" } },
      },
    });

    renderLoginPage();

    expect(await screen.findByRole("button", { name: "Retry" })).toBeEnabled();
    expect(
      screen.queryByRole("button", { name: "Continue" }),
    ).not.toBeInTheDocument();
  });

  it("re-issues providers and caps on Retry and continues after success", async () => {
    const bus = catalogEventBus({
      "provider.catalog": { providers: [activeProvider] },
      "provider.readiness": { providers: [activeProvider] },
    });
    const { user } = renderLoginPage();
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Continue" })).toBeEnabled(),
    );
    await act(async () => {
      await Promise.resolve();
      bus.update("catalog.caps", { code: "unavailable" }, "unavailable");
    });
    await user.click(await screen.findByRole("button", { name: "Retry" }));
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Continue" })).toBeEnabled(),
    );
    expect(
      bus.controls
        .at(-1)
        ?.reset?.map(({ topic }) => topic)
        .sort(),
    ).toEqual(["catalog.caps", "provider.catalog", "provider.readiness"]);
    expect(bus.opens).toHaveLength(1);
    expect(
      screen.queryByRole("button", { name: "Retry" }),
    ).not.toBeInTheDocument();
  });

  it("keeps the error state with a busy Retry while the retry is in flight", async () => {
    let release!: () => void;
    const held = new Promise<void>((resolve) => {
      release = resolve;
    });
    const bus = catalogEventBus(
      {
        "provider.catalog": { providers: [activeProvider] },
        "provider.readiness": { providers: [activeProvider] },
      },
      { beforeReset: () => held },
    );
    const { user } = renderLoginPage();
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Continue" })).toBeEnabled(),
    );
    await act(async () => {
      await Promise.resolve();
      bus.update("catalog.caps", { code: "unavailable" }, "unavailable");
    });
    await user.click(await screen.findByRole("button", { name: "Retry" }));

    const busyRetryButton = screen.getByRole("button", { name: "Retry" });
    expect(busyRetryButton).toBeDisabled();
    expect(busyRetryButton).toHaveAttribute("aria-busy", "true");
    expect(
      screen.getByRole("heading", { name: "Unable to Load Providers" }),
    ).toBeInTheDocument();

    release();
    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Continue" })).toBeEnabled();
    });
  });
});

describe("plugin startup prerequisites", () => {
  it.each(["connecting", "installing"] as const)(
    "keeps version disclosure and diagnostics reachable while %s",
    async (connectionStatus) => {
      const { store, user } = renderLoginPage({
        backendReady: false,
        connectionStatus,
        lspPort: 0,
        runtimeVersions: {
          requestedVersion: "wanted",
          selected: {
            state: "last_observed",
            version: "actual",
            source: "local",
          },
        },
      });
      await user.click(
        screen.getByRole("button", { name: "Component versions" }),
      );
      expect(screen.getByText("wanted")).toBeInTheDocument();
      expect(screen.getByText("actual")).toBeInTheDocument();
      expect(screen.getByText("Last observed")).toBeInTheDocument();
      await user.click(
        screen.getByRole("button", { name: "Open daemon diagnostics" }),
      );
      expect(store.getState().pages.at(-1)).toEqual({ name: "refact daemon" });
      expect(
        screen.queryByRole("button", { name: "Continue" }),
      ).not.toBeInTheDocument();
    },
  );

  it.each([
    ["workspace_required", "Open a folder to use Refact"],
    ["workspace_busy", "Another Refact engine is using this folder"],
  ] as const)(
    "renders %s without offline copy, spinning, or network calls",
    async (code, title) => {
      const requests = vi.fn();
      server.use(
        http.get("*/v1/providers", () => {
          requests();
          return HttpResponse.json({ providers: [activeProvider] });
        }),
        http.get("*/v1/caps", () => {
          requests();
          return HttpResponse.json({});
        }),
        http.get("*/v1/ping", () => {
          requests();
          return HttpResponse.text("pong");
        }),
      );
      const { container } = renderLoginPage({
        backendReady: false,
        connectionStatus: "failed",
        lspPort: 0,
        lspUrl: null,
        browserUrl: null,
        connectionIssue: { code, holderPid: 4082485, holderHttpPort: 8005 },
      });

      expect(screen.getByRole("heading", { name: title })).toBeInTheDocument();
      expect(
        screen.queryByText(/unreachable|Connection Problem/i),
      ).not.toBeInTheDocument();
      expect(
        screen.queryByRole("button", { name: /retry|restart|kill/i }),
      ).not.toBeInTheDocument();
      expect(container.querySelector('[aria-busy="true"]')).toBeNull();
      expect(
        screen.queryByRole("button", { name: "Continue" }),
      ).not.toBeInTheDocument();
      expect(screen.getAllByRole("heading")).toHaveLength(1);
      if (code === "workspace_busy") {
        expect(
          screen.getByText("PID 4082485 · HTTP port 8005"),
        ).toBeInTheDocument();
        expect(
          screen.getByText(
            "Use the IDE running that engine, or close that engine yourself to let this plugin connect.",
          ),
        ).toBeInTheDocument();
      } else {
        expect(
          screen.getByText("Open a folder in your IDE."),
        ).toBeInTheDocument();
        expect(screen.queryByText(/PID 4082485/)).not.toBeInTheDocument();
      }
      await new Promise((resolve) => setTimeout(resolve, 30));
      expect(requests).not.toHaveBeenCalled();
    },
  );

  it.each([
    [
      "engine_resolution",
      "Refact could not locate or install the local engine.",
    ],
    ["daemon_start", "Refact could not start or reach the local daemon."],
    ["project_open", "The local daemon could not open this workspace."],
    ["lsp_attach", "Refact could not connect the IDE to the workspace engine."],
    ["health_check", "The workspace engine did not become ready."],
  ] as const)(
    "explains %s failures and opens the existing diagnostics route",
    async (stage, description) => {
      const { store, user } = renderLoginPage({
        backendReady: false,
        connectionStatus: "failed",
        lspPort: 0,
        connectionIssue: { code: "engine_start_failed", stage },
      });
      expect(
        screen.getByRole("heading", { name: "Refact engine could not start" }),
      ).toBeInTheDocument();
      expect(
        screen.getByText(
          `${description} Open daemon diagnostics or check your IDE logs for details.`,
        ),
      ).toBeInTheDocument();
      expect(
        screen.queryByRole("button", { name: "Continue" }),
      ).not.toBeInTheDocument();
      await user.click(
        screen.getByRole("button", { name: "Open daemon diagnostics" }),
      );
      expect(store.getState().pages.at(-1)).toEqual({ name: "refact daemon" });
    },
  );

  it("omits invalid holder metadata", () => {
    renderLoginPage({
      backendReady: false,
      connectionStatus: "failed",
      lspPort: 0,
      connectionIssue: {
        code: "workspace_busy",
        holderPid: -1,
        holderHttpPort: 65536,
      },
    });
    expect(screen.queryByText(/PID|HTTP port/)).not.toBeInTheDocument();
  });

  it("still reports genuine failures without an issue as offline", () => {
    renderLoginPage({
      backendReady: false,
      connectionStatus: "failed",
      lspPort: 0,
    });
    expect(
      screen.getByRole("heading", { name: "Connection Problem" }),
    ).toBeInTheDocument();
    expect(screen.getAllByRole("heading")).toHaveLength(1);
    expect(screen.getAllByText(/not reachable/i)).toHaveLength(1);
    expect(
      screen.queryByRole("button", { name: "Continue" }),
    ).not.toBeInTheDocument();
  });

  it("supports old hosts omitting the additive fields and blocks cached readiness on an issue", async () => {
    catalogEventBus({ "provider.catalog": { providers: [activeProvider] } });
    const { store } = renderLoginPage({});
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Continue" })).toBeEnabled(),
    );
    act(() => {
      store.dispatch(
        updateConfig({
          backendReady: false,
          connectionStatus: "failed",
          lspPort: 0,
          connectionIssue: { code: "workspace_busy" },
        }),
      );
    });
    expect(
      screen.getByRole("heading", {
        name: "Another Refact engine is using this folder",
      }),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Continue" }),
    ).not.toBeInTheDocument();
    act(() => {
      store.dispatch(
        updateConfig({
          backendReady: true,
          connectionStatus: "ready",
          lspPort: 8001,
        }),
      );
    });
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Continue" })).toBeEnabled(),
    );
    expect(
      screen.queryByText("Another Refact engine is using this folder"),
    ).not.toBeInTheDocument();
  });
});

describe("connection issue config compatibility and clearing", () => {
  const issue = { code: "workspace_busy" } as const;
  const withIssue = () =>
    configReducer(undefined, updateConfig({ connectionIssue: issue }));

  it.each(["ready", "connecting", "starting", "installing"] as const)(
    "clears an omitted stale issue on %s",
    (connectionStatus) => {
      expect(
        configReducer(withIssue(), updateConfig({ connectionStatus }))
          .connectionIssue,
      ).toBeNull();
      expect(
        configReducer(
          withIssue(),
          updateConfig({ connectionStatus, connectionIssue: issue }),
        ).connectionIssue,
      ).toEqual(issue);
    },
  );

  it("preserves omission on unrelated/failed updates and allows explicit clearing", () => {
    expect(
      configReducer(undefined, updateConfig({ connectionStatus: "ready" }))
        .connectionIssue,
    ).toBeNull();
    expect(
      configReducer(withIssue(), updateConfig({ lspPort: 0 })).connectionIssue,
    ).toEqual(issue);
    expect(
      configReducer(withIssue(), updateConfig({ connectionStatus: "failed" }))
        .connectionIssue,
    ).toEqual(issue);
    expect(
      configReducer(withIssue(), updateConfig({ connectionIssue: null }))
        .connectionIssue,
    ).toBeNull();
    expect(
      configReducer(withIssue(), updateConfig({ connectionIssue: undefined }))
        .connectionIssue,
    ).toBeNull();
  });
});
