import { http, HttpResponse } from "msw";
import { act } from "react-dom/test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { daemonEventBus, daemonKey } from "../../__fixtures__/daemonEventBus";
import { server } from "../../utils/mockServer";
import { render, screen, waitFor, within } from "../../utils/test-utils";
import { RefactDaemonPage } from "./RefactDaemonPage";

const identityKey = daemonKey("daemon.identity");
const workersKey = daemonKey("daemon.workers");
const settingsKey = daemonKey("daemon.settings");
const updateKey = daemonKey("daemon.update");

const dashboardConfig = {
  apiKey: "worker-only-token",
  host: "web" as const,
  surface: "dashboard" as const,
  engineServed: true,
  lspPort: 8488,
  themeProps: {},
};

const worker = {
  project_id: "project-1",
  slug: "refact-main",
  root: "/workspace/refact",
  pinned: true,
  last_active_ms: null,
  state: "running",
  pid: 2345,
  http_port: 8491,
  lsp_port: 8492,
  lsp_clients: 3,
  busy_chats: 1,
  exec_running: 2,
  live_proxy_streams: 4,
  cron_next_fire_ms: null,
  idle_deadline_ms: null,
  last_status_report_ms: null,
  last_error: null,
};

function identity(version = "0.9.1") {
  return {
    pid: 1234,
    version,
    port: 8488,
    started_at_ms: Date.now() - 3_906_000,
  };
}

function settings(username: string) {
  return {
    bind: "127.0.0.1",
    lan_enabled: false,
    mdns_enabled: false,
    auth_enabled: true,
    username,
    has_password: true,
    hostname_local: "refact.local",
    urls: { loopback: `${window.location.origin}/`, mdns: "" },
  };
}

function renderDashboard(onBack = vi.fn()) {
  return render(<RefactDaemonPage backFromDaemon={onBack} />, {
    preloadedState: { config: dashboardConfig },
  });
}

const requests: string[] = [];
function recordRequest({ request }: { request: Request }) {
  requests.push(`${request.method} ${request.url}`);
}

const daemonUrl = (path: string) =>
  new URL(`/daemon/v1/${path}`, window.location.origin).toString();

describe("RefactDaemonPage", () => {
  beforeEach(() => {
    requests.length = 0;
    server.use(
      http.get(
        "*/_refact/network",
        () => new HttpResponse(null, { status: 404 }),
      ),
    );
    server.events.on("request:start", recordRequest);
  });

  afterEach(() => {
    server.events.removeListener("request:start", recordRequest);
  });

  it.each([
    {
      name: "workspace web",
      config: {
        ...dashboardConfig,
        surface: "workspace" as const,
        engineServed: false,
        lspUrl:
          "https://user:password@daemon.example.test/p/project-1/v1/ping?token=worker-only-token#fragment",
      },
      href: "https://daemon.example.test/",
    },
    {
      name: "VS Code",
      config: {
        ...dashboardConfig,
        host: "vscode" as const,
        daemonPort: 19481,
        lspUrl: "https://worker.example.test/p/project-1/v1/ping?secret=token",
      },
      href: "http://127.0.0.1:19481/",
    },
  ])(
    "only offers a sanitized dashboard link in $name",
    async ({ config, href }) => {
      const onBack = vi.fn();
      const { user } = render(<RefactDaemonPage backFromDaemon={onBack} />, {
        preloadedState: { config },
      });

      expect(
        screen.getByRole("heading", { name: "Daemon dashboard required" }),
      ).toBeInTheDocument();
      const link = screen.getByRole("link", { name: "Open daemon dashboard" });
      expect(link).toHaveAttribute("href", href);
      expect(link).toHaveAttribute("target", "_blank");
      expect(link).toHaveAttribute("rel", "noopener noreferrer");
      expect(
        screen.queryByRole("table", { name: "Daemon workers" }),
      ).toBeNull();
      expect(
        screen.queryByRole("button", { name: "Restart daemon" }),
      ).toBeNull();

      await user.click(screen.getByRole("button", { name: "Back" }));
      expect(onBack).toHaveBeenCalledTimes(1);
      expect(requests).toEqual([]);
    },
  );

  it("renders and refreshes live daemon and worker snapshots over the same root bus", async () => {
    const bus = daemonEventBus();
    bus.snapshot(identityKey, identity());
    bus.snapshot(workersKey, [
      { ...worker, cron_next_fire_ms: Date.now() + 60_000 },
    ]);
    bus.snapshot(settingsKey, settings("daemon-user"));
    bus.snapshot(updateKey, { phase: "idle" });
    const onBack = vi.fn();
    const { store, user } = renderDashboard(onBack);
    bus.start(store);

    const table = await screen.findByRole("table", { name: "Daemon workers" });
    expect(
      screen.getByRole("heading", { name: "Refact Daemon" }),
    ).toBeVisible();
    expect(screen.getAllByText("0.9.1").length).toBeGreaterThan(0);
    expect(screen.getByText("1h 5m")).toBeInTheDocument();
    expect(screen.getByText("1 pending")).toBeInTheDocument();
    expect(screen.getByText(/^\d+ ms$/)).toBeInTheDocument();
    expect(within(table).getByText("refact-main")).toBeInTheDocument();
    expect(within(table).getByText("/workspace/refact")).toBeInTheDocument();
    expect(within(table).getByText("running")).toBeInTheDocument();
    expect(await screen.findByDisplayValue("daemon-user")).toBeInTheDocument();
    expect(await screen.findByText("idle")).toBeInTheDocument();
    expect(bus.has(identityKey)).toBe(true);
    expect(bus.has(workersKey)).toBe(true);
    expect(bus.has(settingsKey)).toBe(true);
    expect(bus.has(updateKey)).toBe(true);

    act(() => {
      bus.snapshot(identityKey, identity("0.9.2"));
      bus.snapshot(workersKey, [{ ...worker, slug: "refact-renamed" }]);
    });
    expect(
      await within(table).findByText("refact-renamed"),
    ).toBeInTheDocument();
    expect(screen.getAllByText("0.9.2").length).toBeGreaterThan(0);
    expect(screen.queryByText("0.9.1")).not.toBeInTheDocument();
    expect(screen.queryByText("refact-main")).not.toBeInTheDocument();
    expect(screen.getByText("0 pending")).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Refresh" }));
    await waitFor(() => {
      expect(bus.controls.flatMap(({ reset }) => reset ?? [])).toEqual(
        expect.arrayContaining([identityKey, workersKey]),
      );
      expect(screen.getByText("Live")).toBeVisible();
    });
    expect(bus.opens).toEqual([daemonUrl("event-bus")]);
    for (const request of bus.requests) {
      expect(request.credentials).toBe("same-origin");
      expect(request.headers.has("authorization")).toBe(false);
    }
    const capabilityProbe = `GET ${window.location.origin}/_refact/network`;
    expect(requests.filter((request) => request === capabilityProbe)).toEqual([
      capabilityProbe,
    ]);
    expect(requests.filter((request) => request !== capabilityProbe)).toEqual([
      `GET ${daemonUrl("event-bus")}`,
      ...bus.controls.map(() => `POST ${daemonUrl("event-bus/control")}`),
    ]);

    await user.click(screen.getByRole("button", { name: "Back" }));
    expect(onBack).toHaveBeenCalledTimes(1);
  });

  it("clears unsaved credentials, stale workers, and restart confirmation on a new daemon instance", async () => {
    const bus = daemonEventBus();
    bus.snapshot(identityKey, identity("daemon-A-version"));
    bus.snapshot(workersKey, [worker]);
    bus.snapshot(settingsKey, settings("daemon-A-user"));
    let restartPosts = 0;
    server.use(
      http.post(daemonUrl("restart"), () => {
        restartPosts++;
        return HttpResponse.json({ success: true, restarting: true });
      }),
    );
    const { store, user } = renderDashboard();
    bus.start(store);

    const username = await screen.findByDisplayValue("daemon-A-user");
    const originalInstance = store.getState().eventBus.identity?.instance_id;
    expect(originalInstance).toBeDefined();
    expect(
      within(screen.getByRole("table", { name: "Daemon workers" })).getByText(
        "refact-main",
      ),
    ).toBeVisible();
    await user.clear(username);
    await user.type(username, "unsaved-user-A");
    await user.type(screen.getByLabelText("Password"), "unsaved-password-A");
    await user.click(screen.getByRole("button", { name: "Restart daemon" }));
    expect(
      screen.getByRole("button", { name: "Confirm restart" }),
    ).toBeVisible();
    expect(restartPosts).toBe(0);

    act(() => {
      bus.restart();
      bus.snapshot(identityKey, identity("daemon-B-version"));
      bus.snapshot(workersKey, []);
      bus.snapshot(settingsKey, settings("daemon-B-user"));
    });
    expect(await screen.findByDisplayValue("daemon-B-user")).toBeVisible();
    expect(store.getState().eventBus.identity?.instance_id).not.toBe(
      originalInstance,
    );
    expect(bus.opens).toEqual([daemonUrl("event-bus"), daemonUrl("event-bus")]);
    expect(
      screen.queryByDisplayValue("unsaved-user-A"),
    ).not.toBeInTheDocument();
    expect(screen.getByLabelText("Password")).toHaveValue("");
    expect(screen.queryByText("daemon-A-version")).not.toBeInTheDocument();
    expect(screen.queryByText("refact-main")).not.toBeInTheDocument();
    expect(
      within(screen.getByRole("table", { name: "Daemon workers" })).getByText(
        "No workers reported by daemon.",
      ),
    ).toBeVisible();
    expect(
      screen.queryByRole("button", { name: "Confirm restart" }),
    ).toBeNull();
    expect(restartPosts).toBe(0);

    await user.click(screen.getByRole("button", { name: "Restart daemon" }));
    expect(restartPosts).toBe(0);
    await user.click(screen.getByRole("button", { name: "Confirm restart" }));
    expect(await screen.findByText("Daemon is restarting…")).toBeVisible();
    expect(restartPosts).toBe(1);
  });

  it("distinguishes topic auth denial from an empty workers list without falling back to REST", async () => {
    const bus = daemonEventBus();
    bus.snapshot(identityKey, identity());
    bus.deny(workersKey);
    bus.deny(settingsKey);
    const { store } = renderDashboard();
    bus.start(store);

    const table = await screen.findByRole("table", { name: "Daemon workers" });
    expect(
      within(table).getByText("Workers hidden — daemon auth enabled"),
    ).toBeInTheDocument();
    expect(
      within(table).queryByText("No workers reported by daemon."),
    ).not.toBeInTheDocument();
    expect(
      await screen.findByText("Settings hidden — daemon auth enabled"),
    ).toBeInTheDocument();
    expect(screen.getByText("0 pending")).toBeInTheDocument();
    expect(requests).toEqual([
      `GET ${daemonUrl("event-bus")}`,
      ...bus.controls.map(() => `POST ${daemonUrl("event-bus/control")}`),
    ]);
  });

  it("reports a rejected root bus without opening any daemon REST reads", async () => {
    const bus = daemonEventBus();
    server.use(
      http.get(
        daemonUrl("event-bus"),
        () => new HttpResponse(null, { status: 401 }),
      ),
    );
    const { store } = renderDashboard();
    bus.start(store);

    expect(
      await screen.findByText("Daemon authentication required"),
    ).toBeVisible();
    const retry = screen.getByRole("button", { name: "Retry" });
    expect(retry).toBeDisabled();
    expect(retry).not.toHaveAttribute("aria-busy", "true");
    expect(screen.queryByText("Loading daemon status")).not.toBeInTheDocument();
    expect(screen.queryByRole("table", { name: "Daemon workers" })).toBeNull();
    expect(requests).toEqual([`GET ${daemonUrl("event-bus")}`]);
  });
});
