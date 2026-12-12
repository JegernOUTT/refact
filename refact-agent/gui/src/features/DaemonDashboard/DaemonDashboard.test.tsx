import { http, HttpResponse } from "msw";
import { describe, expect, it, onTestFinished } from "vitest";

import { setUpStore } from "../../app/store";
import { daemonEventBus, daemonKey } from "../../__fixtures__/daemonEventBus";
import { server } from "../../utils/mockServer";
import { render, screen, waitFor, within } from "../../utils/test-utils";
import { InnerApp } from "../App";
import { provideSessionPermissions } from "../Auth/AuthGate/authPermissions";
import { navigateDashboard, selectDashboardNavigation } from "./dashboardSlice";

const dashboardConfig = {
  apiKey: "",
  host: "web" as const,
  lspPort: 8488,
  lspUrl: "http://127.0.0.1:8488",
  surface: "dashboard" as const,
  themeProps: {},
};

describe("dashboardSlice", () => {
  it("navigates with page parameters", () => {
    const store = setUpStore();

    store.dispatch(
      navigateDashboard({ page: "projects", params: { project: "p1" } }),
    );

    expect(selectDashboardNavigation(store.getState())).toEqual({
      page: "projects",
      params: { project: "p1" },
    });
  });
});

describe("App dashboard surface", () => {
  it("keeps the admin console live without offering host operations or subscriptions", async () => {
    const store = setUpStore({ config: dashboardConfig });
    const bus = daemonEventBus();
    bus.snapshot(daemonKey("daemon.identity"), {
      pid: 10,
      version: "9.1.0",
      port: 8488,
      started_at_ms: Date.now(),
    });
    bus.snapshot(daemonKey("daemon.workers"), []);
    const view = render(
      provideSessionPermissions(
        {
          mode: "on",
          caller: {
            kind: "account",
            account: { id: "admin", username: "Ada", role: "admin" },
          },
        },
        <InnerApp />,
      ),
      { store },
    );
    bus.start(store);
    expect(await screen.findByText("Live")).toBeVisible();
    expect(
      screen.getByRole("button", { name: "Sign out" }).closest("form"),
    ).toHaveAttribute("action", "v1/auth/logout");
    expect(screen.getByRole("heading", { name: "Projects" })).toBeVisible();
    for (const name of ["Settings", "Engines", "Add project"]) {
      expect(screen.queryByRole("button", { name })).toBeNull();
    }
    await view.user.click(screen.getByRole("button", { name: "Home" }));
    expect(screen.queryByRole("button", { name: "Add project" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Setup" })).toBeNull();
    store.dispatch(navigateDashboard({ page: "settings", params: {} }));
    expect(await screen.findByText("This page is unavailable")).toBeVisible();
    const topics = bus.controls.flatMap((control) =>
      (control.replace ?? []).map(({ topic }) => topic),
    );
    expect(topics).toContain("daemon.workers");
    for (const topic of [
      "daemon.settings",
      "daemon.runtime",
      "daemon.update",
    ]) {
      expect(topics).not.toContain(topic);
    }
  });

  it("renders the dashboard shell and all navigation destinations", async () => {
    const store = setUpStore({ config: dashboardConfig });
    const bus = daemonEventBus();
    bus.snapshot(daemonKey("daemon.identity"), {
      pid: 10,
      version: "9.1.0",
      port: 8488,
      started_at_ms: Date.now() - 3_700_000,
    });
    bus.snapshot(daemonKey("daemon.workers"), []);
    const view = render(<InnerApp />, { store });
    bus.start(store);

    expect(screen.getByTestId("daemon-dashboard-shell")).toBeInTheDocument();
    expect(await screen.findByText("Live")).toBeInTheDocument();
    expect(
      screen.getByText(/v9\.1\.0 · 1h 1m · 0 workers/),
    ).toBeInTheDocument();
    for (const label of [
      "Home",
      "Projects",
      "Engines",
      "Active chats",
      "Logs",
      "Scheduler",
      "Usage",
      "Diagnostics",
      "Settings",
    ]) {
      expect(screen.getByRole("button", { name: label })).toBeInTheDocument();
    }

    await view.user.click(screen.getByRole("button", { name: "Diagnostics" }));
    expect(selectDashboardNavigation(store.getState()).page).toBe("doctor");
    expect(screen.getByRole("heading", { name: "Doctor" })).toBeInTheDocument();
  });

  it("replaces the Projects loading state when the root bus rejects authentication", async () => {
    const store = setUpStore({ config: dashboardConfig });
    const bus = daemonEventBus();
    const busUrl = new URL("/daemon/v1/event-bus", window.location.href).href;
    const requests: string[] = [];
    const recordRequest = ({ request }: { request: Request }) => {
      requests.push(`${request.method} ${request.url}`);
    };
    server.events.on("request:start", recordRequest);
    onTestFinished(() => {
      server.events.removeListener("request:start", recordRequest);
    });
    server.use(http.get(busUrl, () => new HttpResponse(null, { status: 401 })));
    const { user } = render(<InnerApp />, { store });
    const main = within(screen.getByRole("main"));
    expect(
      main.getByRole("status", { name: "Loading projects" }),
    ).toBeVisible();

    bus.start(store);
    await waitFor(() => {
      expect(store.getState().eventBus).toMatchObject({
        status: "failed",
        error: { code: "unauthorized", status: 401 },
      });
    });
    expect(store.getState().eventBus.identity).toBeUndefined();
    expect(main.getByRole("alert")).toHaveTextContent(
      "Daemon authentication required",
    );
    expect(main.queryByRole("status", { name: "Loading projects" })).toBeNull();
    expect(main.queryByRole("button", { name: "Retry" })).toBeNull();

    await user.click(screen.getByRole("button", { name: "Settings" }));
    expect(main.getByRole("heading", { name: "Settings" })).toBeVisible();
    expect(
      main.getByRole("link", { name: "Open legacy picker" }),
    ).toHaveAttribute("href", "/picker");
    expect(main.getByRole("button", { name: "Restart daemon" })).toBeDisabled();
    expect(requests).toEqual([`GET ${busUrl}`]);
  });

  it("keeps loaded Projects content in place during a bus reconnect", async () => {
    const store = setUpStore({ config: dashboardConfig });
    const bus = daemonEventBus();
    bus.snapshot(daemonKey("daemon.identity"), {
      pid: 10,
      version: "9.1.0",
      port: 8488,
      started_at_ms: Date.now(),
    });
    bus.snapshot(daemonKey("daemon.workers"), []);
    render(<InnerApp />, { store });
    bus.start(store);

    expect(await screen.findByText("Live")).toBeVisible();
    const heading = screen.getByRole("heading", { name: "Projects" });
    expect(bus.opens).toHaveLength(1);
    bus.close();

    await waitFor(() => {
      expect(store.getState().eventBus.status).toBe("reconnecting");
      expect(screen.getByRole("heading", { name: "Projects" })).toBe(heading);
      expect(screen.queryByRole("alert")).toBeNull();
    });
  });

  it.each([
    ["workspace web", { ...dashboardConfig, surface: "workspace" as const }],
    [
      "IDE host",
      {
        ...dashboardConfig,
        host: "vscode" as const,
        surface: undefined,
      },
    ],
  ])("keeps dashboard chrome out of the %s surface", (_name, config) => {
    const store = setUpStore({ config });

    expect(store.getState().config.surface).not.toBe("dashboard");
    render(<InnerApp />, { store });

    expect(screen.queryByTestId("daemon-dashboard-shell")).toBeNull();
  });
});
