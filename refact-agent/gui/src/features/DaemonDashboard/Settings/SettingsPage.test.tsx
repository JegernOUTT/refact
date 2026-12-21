import { http, HttpResponse } from "msw";
import { act } from "react-dom/test-utils";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import {
  daemonEventBus,
  daemonKey,
} from "../../../__fixtures__/daemonEventBus";
import type {
  DaemonSettings,
  DaemonUpdateStatus,
} from "../../../services/refact/daemon";
import { daemonApi } from "../../../services/refact/daemon";
import type { RuntimeObservedStatus } from "../../../services/refact/runtimeCoordinator";
import { server } from "../../../utils/mockServer";
import { render, screen, waitFor } from "../../../utils/test-utils";
import { DaemonDashboardShell } from "../DaemonDashboardShell";

const CONFIG_STATE = {
  config: {
    apiKey: "",
    host: "web" as const,
    engineServed: true,
    lspPort: 8488,
    surface: "dashboard" as const,
    themeProps: {},
  },
  daemonDashboard: { navigation: { page: "settings" as const, params: {} } },
};

const identityKey = daemonKey("daemon.identity");
const settingsKey = daemonKey("daemon.settings");
const workersKey = daemonKey("daemon.workers");
const runtimeKey = daemonKey("daemon.runtime");
const updateKey = daemonKey("daemon.update");

const workers = [
  {
    project_id: "project-first",
    slug: "first",
    root: "/work/first",
    pinned: false,
    last_active_ms: null,
    state: "running",
    pid: 1,
    http_port: 8491,
    lsp_port: 8492,
    lsp_clients: 0,
    busy_chats: 0,
    exec_running: 0,
    live_proxy_streams: 0,
    cron_next_fire_ms: null,
    idle_deadline_ms: null,
    last_status_report_ms: null,
    last_error: null,
  },
  {
    project_id: "project-pinned",
    slug: "pinned-project",
    root: "/work/pinned",
    pinned: true,
    last_active_ms: null,
    state: "running",
    pid: 2,
    http_port: 8011,
    lsp_port: 8012,
    lsp_clients: 0,
    busy_chats: 0,
    exec_running: 0,
    live_proxy_streams: 0,
    cron_next_fire_ms: null,
    idle_deadline_ms: null,
    last_status_report_ms: null,
    last_error: null,
  },
];

function daemonSettings(
  overrides: Partial<DaemonSettings> = {},
): DaemonSettings {
  return {
    bind: "127.0.0.1",
    lan_enabled: false,
    mdns_enabled: false,
    auth_enabled: false,
    username: null,
    has_username: false,
    has_password: false,
    hostname_local: "refact.local",
    urls: {
      loopback: "http://127.0.0.1:8488/",
      mdns: "http://refact.local:8488/",
    },
    ...overrides,
  };
}

function daemonIdentity(version = "1.0.0") {
  return {
    pid: 123,
    version,
    port: 8488,
    started_at_ms: Date.now(),
  };
}

const idleUpdateStatus: DaemonUpdateStatus = {
  phase: "idle",
  detail: null,
  target_version: null,
  started_at_ms: null,
  finished_at_ms: null,
};

const runtimeDiagnostic = "Runtime observation from the daemon";
const runtimeStatus: RuntimeObservedStatus = {
  running_build: {
    version: "1.2.3",
    executable: null,
    managed: true,
    dev_build: false,
  },
  status: {
    selection_revision: 0,
    selected: { state: "unknown" },
    installed: { state: "unknown" },
    staged: { state: "unknown" },
    running: { state: "unknown" },
  },
  target: "x86_64-unknown-linux-gnu",
  diagnostics: [runtimeDiagnostic],
  activation_supported: false,
  restart_dispatched: false,
};

function renderPage(settings = daemonSettings()) {
  const bus = daemonEventBus();
  bus.snapshot(identityKey, daemonIdentity());
  bus.snapshot(settingsKey, settings);
  bus.snapshot(workersKey, workers);
  bus.snapshot(runtimeKey, runtimeStatus);
  bus.snapshot(updateKey, idleUpdateStatus);
  const view = render(<DaemonDashboardShell />, {
    preloadedState: CONFIG_STATE,
  });
  bus.start(view.store);
  return { ...view, bus };
}

const commands: string[] = [];
function recordCommand({ request }: { request: Request }) {
  const { pathname, search } = new URL(request.url);
  if (
    pathname.startsWith("/daemon/v1/") &&
    pathname !== "/daemon/v1/event-bus" &&
    pathname !== "/daemon/v1/event-bus/control"
  ) {
    commands.push(`${request.method} ${pathname}${search}`);
  }
}

describe("DaemonDashboard Settings", () => {
  beforeEach(() => {
    commands.length = 0;
    server.use(
      http.get(
        "*/_refact/network",
        () => new HttpResponse(null, { status: 404 }),
      ),
    );
    server.events.on("request:start", recordCommand);
  });

  afterEach(() => {
    server.events.removeListener("request:start", recordCommand);
  });

  it("keeps credential edits local without stale LAN values or duplicate controls", async () => {
    const live = {
      kind: "daemon",
      enabled: true,
      remote: true,
      mdns: false,
      url: "https://refact.local:8443/",
      local_url: "http://127.0.0.1:8488/",
      ca_url: "http://127.0.0.1:8488/_refact/ca.crt",
      fingerprint: "cd".repeat(32),
      expires_at_ms: null,
      pending: [],
      devices: [],
    };
    let credentials: unknown;
    let discovery: unknown;
    server.use(
      http.get("*/_refact/network", () => HttpResponse.json(live)),
      http.post("*/_refact/network", async ({ request }) => {
        discovery = await request.json();
        return HttpResponse.json({ ...live, mdns: true });
      }),
      http.post("*/daemon/v1/settings", async ({ request }) => {
        credentials = await request.json();
        return HttpResponse.json({ success: true, restarting: true });
      }),
    );
    const { user } = renderPage();
    await screen.findByRole("heading", { name: "Network access" });
    expect(
      screen.queryByRole("switch", { name: "Local network access" }),
    ).toBeNull();
    expect(screen.queryByText("Reachable URLs")).toBeNull();
    const mdns = screen.getByRole("switch", { name: "mDNS discovery" });
    await user.click(mdns);
    await waitFor(() => expect(mdns).toBeChecked());
    expect(discovery).toEqual({ action: "discovery", mdns: true });
    expect(commands).toEqual([]);
    await user.type(screen.getByLabelText("Basic-auth username"), "user");
    await user.tab();
    await waitFor(() =>
      expect(credentials).toEqual({
        lan_enabled: true,
        mdns_enabled: true,
        auth_enabled: false,
        username: "user",
      }),
    );
    expect(commands).toEqual(["POST /daemon/v1/settings"]);
  });

  it("clears matching codes on daemon replacement and does not fall back to LAN or credentials if denied", async () => {
    let allowed = true;
    server.use(
      http.get("*/_refact/network", () =>
        allowed
          ? HttpResponse.json({
              kind: "daemon",
              enabled: true,
              remote: true,
              mdns: false,
              url: "https://refact.local:8443/",
              local_url: "http://127.0.0.1:8488/",
              ca_url: "http://127.0.0.1:8488/_refact/ca.crt",
              fingerprint: "cd".repeat(32),
              expires_at_ms: null,
              devices: [],
              pending: [
                {
                  id: "phone",
                  name: "Phone",
                  code: "007655",
                  expires_at_ms: Date.now() + 60_000,
                },
              ],
            })
          : HttpResponse.json({ error: "host only" }, { status: 403 }),
      ),
    );
    const { bus, user } = renderPage();
    await screen.findByText("007655");
    await user.click(screen.getByRole("checkbox", { name: /code matches/ }));
    expect(screen.getByRole("button", { name: "Approve" })).toBeEnabled();
    allowed = false;
    act(() => bus.restart());
    await screen.findByText("Manage on the host");
    expect(screen.queryByText("007655")).toBeNull();
    expect(
      screen.queryByRole("switch", { name: "Local network access" }),
    ).toBeNull();
    expect(screen.queryByLabelText("Basic-auth username")).toBeNull();
    expect(commands).toEqual([]);
  });

  it("refuses LAN without credentials and does not call the mutation", async () => {
    let settingsPosts = 0;
    server.use(
      http.post("*/daemon/v1/settings", () => {
        settingsPosts += 1;
        return HttpResponse.json({ success: true, restarting: true });
      }),
    );
    const { user } = renderPage();

    await user.click(
      await screen.findByRole("switch", { name: "Local network access" }),
    );

    expect(
      await screen.findByText(
        "LAN access requires authentication with a username and password.",
      ),
    ).toBeInTheDocument();
    expect(settingsPosts).toBe(0);
  });

  it("preserves hidden configured credentials when changing discovery", async () => {
    let posted: unknown;
    server.use(
      http.post("*/daemon/v1/settings", async ({ request }) => {
        posted = await request.json();
        return HttpResponse.json({ success: true, restarting: true });
      }),
    );
    const { user } = renderPage(
      daemonSettings({
        lan_enabled: true,
        auth_enabled: true,
        has_username: true,
        has_password: true,
      }),
    );
    expect(
      await screen.findByRole("textbox", { name: "Basic-auth username" }),
    ).toHaveValue("");
    await user.click(screen.getByRole("switch", { name: /mDNS/i }));
    await waitFor(() =>
      expect(posted).toEqual({
        lan_enabled: true,
        auth_enabled: true,
        mdns_enabled: true,
      }),
    );
  });

  it("blur-saves daemon settings with the edited credentials", async () => {
    let postedBody: unknown = null;
    server.use(
      http.post("*/daemon/v1/settings", async ({ request }) => {
        postedBody = await request.json();
        return HttpResponse.json({ success: true, restarting: true });
      }),
    );
    const { user } = renderPage(
      daemonSettings({
        auth_enabled: true,
        username: "old-user",
        has_password: true,
      }),
    );
    const username = await screen.findByRole("textbox", {
      name: "Basic-auth username",
    });

    await user.clear(username);
    await user.type(username, "new-user");
    await user.tab();

    await waitFor(() => {
      expect(postedBody).toEqual({
        lan_enabled: false,
        mdns_enabled: false,
        auth_enabled: true,
        username: "new-user",
      });
    });
    expect(await screen.findByText("Restarting…")).toBeInTheDocument();
  });

  it("shows backend validation errors from settings saves", async () => {
    server.use(
      http.post("*/daemon/v1/settings", () =>
        HttpResponse.json(
          { error: "The daemon rejected these settings." },
          { status: 400 },
        ),
      ),
    );
    const { user } = renderPage();

    await user.click(
      await screen.findByRole("switch", { name: "mDNS discovery" }),
    );

    expect(
      await screen.findByText("The daemon rejected these settings."),
    ).toBeInTheDocument();
  });

  it("uses the secure browser URL for sharing even without mDNS advertisement", async () => {
    const https = "https://refact.local:8443/";
    const loopback = "http://127.0.0.1:8488/";
    renderPage(
      daemonSettings({
        lan_enabled: true,
        mdns_enabled: false,
        urls: { https, loopback, mdns: "" },
      }),
    );
    expect(
      await screen.findByRole("img", { name: `QR code for ${https}` }),
    ).toBeVisible();
    expect(screen.getByRole("link", { name: https })).toHaveAttribute(
      "href",
      https,
    );
    expect(screen.queryByText(loopback)).not.toBeInTheDocument();
  });

  it("renders a QR code and defaults provider links to the pinned project", async () => {
    const { bus } = renderPage(
      daemonSettings({
        bind: "0.0.0.0",
        lan_enabled: true,
        mdns_enabled: true,
        auth_enabled: true,
        username: "refact",
        has_password: true,
      }),
    );
    const qr = await screen.findByRole("img", {
      name: "QR code for http://refact.local:8488/",
    });
    expect(qr.querySelector("svg")).not.toBeNull();
    expect(screen.getByText("http://refact.local:8488/")).toBeInTheDocument();

    const providerLink = await screen.findByRole("link", {
      name: "Open provider settings for pinned-project",
    });
    expect(providerLink).toHaveAttribute("href", "/p/project-pinned/");
    expect(
      screen.getByRole("combobox", { name: "Provider settings project" }),
    ).toHaveTextContent("pinned-project · pinned");
    expect(
      screen.getByText(
        "Providers, models and API keys are configured per project.",
      ),
    ).toBeInTheDocument();
    for (const section of [
      "Daemon",
      "Providers & Models",
      "Updates",
      "Runtime",
      "Danger zone",
    ]) {
      expect(
        screen.getByRole("heading", { name: section }),
      ).toBeInTheDocument();
    }
    expect(await screen.findByText(runtimeDiagnostic)).toBeVisible();
    expect(screen.getByText(/v1\.0\.0 .* 2 workers/)).toBeVisible();
    for (const key of [
      identityKey,
      settingsKey,
      workersKey,
      runtimeKey,
      updateKey,
    ]) {
      expect(bus.has(key)).toBe(true);
    }
    expect(bus.opens).toHaveLength(1);
    expect(commands).toEqual([]);
  });

  it("previews an exact engine without installing until the user approves", async () => {
    const preparations: unknown[] = [];
    const installs: unknown[] = [];
    const version = "8.7.1-main-298-86d0dde2";
    server.use(
      http.post("*/daemon/v1/update/engine/prepare", async ({ request }) => {
        preparations.push(await request.json());
        return HttpResponse.json({
          daemon_version: "8.9.0",
          approval: "fixture-approval",
          blocked: null,
          candidate: {
            source: "release",
            version,
            prerelease: true,
            host_target: "x86_64-unknown-linux-gnu",
            platforms: [
              { target: "x86_64-unknown-linux-gnu", available: true },
            ],
          },
        });
      }),
      http.post("*/daemon/v1/update/engine/confirm", async ({ request }) => {
        installs.push(await request.json());
        return HttpResponse.json({ installed: true, engine: { version } });
      }),
    );
    const { user } = renderPage();
    const input = await screen.findByRole("textbox", {
      name: "Engine version or local build path",
    });
    await user.type(input, version);
    await user.click(screen.getByRole("button", { name: "Preview engine" }));
    const approve = await screen.findByRole("button", {
      name: "Approve and install engine",
    });
    expect(preparations).toEqual([{ source: version }]);
    expect(installs).toEqual([]);
    expect(screen.getByText(`Engine ${version} (prerelease)`)).toBeVisible();
    expect(screen.getByText(/Daemon 8\.9\.0 unchanged/)).toBeVisible();
    await user.click(approve);
    expect(await screen.findByText(`Engine ${version} selected`)).toBeVisible();
    expect(installs).toEqual([{ approval: "fixture-approval" }]);
  });

  it("installs once, displays live update phases, and waits for a new daemon instance", async () => {
    const installBodies: unknown[] = [];
    server.use(
      http.get("*/daemon/v1/update/check", () =>
        HttpResponse.json({
          current_version: "1.0.0",
          latest_version: "1.1.0",
          update_available: true,
          releases: [],
          checked_at_ms: 200,
        }),
      ),
      http.post("*/daemon/v1/update/install", async ({ request }) => {
        installBodies.push(await request.json());
        return HttpResponse.json(
          { started: true, target_version: "1.1.0" },
          { status: 202 },
        );
      }),
    );
    const { bus, store, user } = renderPage();
    expect(await screen.findByText("Live")).toBeVisible();
    const initialInstance = store.getState().eventBus.identity?.instance_id;
    expect(initialInstance).toBeDefined();

    await user.click(screen.getByRole("button", { name: "Check for updates" }));
    expect(await screen.findByText("Version 1.1.0")).toBeInTheDocument();

    const install = screen.getByRole("button", { name: "Install update" });
    await user.click(install);
    await waitFor(() => expect(installBodies).toEqual([{ version: "1.1.0" }]));
    expect(screen.queryByText("checking")).not.toBeInTheDocument();

    const progress = {
      ...idleUpdateStatus,
      target_version: "1.1.0",
      started_at_ms: 201,
    };
    const phases = [
      { ...progress, phase: "checking", detail: "Checking the release" },
      { ...progress, phase: "downloading", detail: "Downloading update" },
      {
        ...progress,
        phase: "restarting",
        detail: "installed 1.1.0",
        finished_at_ms: 202,
      },
    ] satisfies DaemonUpdateStatus[];
    for (const phase of phases) {
      act(() => bus.snapshot(updateKey, phase));
      expect(await screen.findByText(phase.phase)).toBeVisible();
      expect(screen.getByText(phase.detail)).toBeVisible();
      expect(install).toBeDisabled();
    }
    expect(bus.opens).toHaveLength(1);
    expect(commands).not.toContain("POST /daemon/v1/restart");
    expect(screen.queryByText("Daemon reconnected.")).not.toBeInTheDocument();

    act(() => bus.close());
    expect(
      await screen.findByText("Reconnecting to the daemon…"),
    ).toBeVisible();
    expect(await screen.findByText("Live")).toBeVisible();
    expect(bus.opens).toHaveLength(2);
    expect(store.getState().eventBus.identity?.instance_id).toBe(
      initialInstance,
    );
    expect(screen.queryByText("Daemon reconnected.")).not.toBeInTheDocument();

    act(() => {
      bus.restart();
      bus.snapshot(identityKey, daemonIdentity("1.1.0"));
      bus.snapshot(updateKey, idleUpdateStatus);
    });
    expect(await screen.findByText("Daemon reconnected.")).toBeVisible();
    expect(await screen.findByText(/v1\.1\.0 .* 2 workers/)).toBeVisible();
    expect(store.getState().eventBus.identity?.instance_id).not.toBe(
      initialInstance,
    );
    expect(screen.queryByText("installed 1.1.0")).not.toBeInTheDocument();
    expect(bus.opens).toHaveLength(3);
    expect(commands).toEqual([
      "GET /daemon/v1/update/check?refresh=true",
      "POST /daemon/v1/update/install",
    ]);
  });

  it("discards an old offer and a late check response when the daemon is replaced", async () => {
    const installBodies: unknown[] = [];
    let checks = 0;
    let finishOldCheck: (() => void) | undefined;
    server.use(
      http.get("*/daemon/v1/update/check", async () => {
        const check = ++checks;
        if (check === 2) {
          await new Promise<void>((resolve) => {
            finishOldCheck = resolve;
          });
        }
        return HttpResponse.json({
          current_version: check < 3 ? "1.0.0" : "1.2.0",
          latest_version: check < 3 ? "1.1.0" : "1.3.0",
          update_available: true,
          releases: [],
          checked_at_ms: check,
        });
      }),
      http.post("*/daemon/v1/update/install", async ({ request }) => {
        installBodies.push(await request.json());
        return HttpResponse.json({ started: true, target_version: "1.3.0" });
      }),
    );
    const { bus, store, user } = renderPage();
    await screen.findByText("Live");
    const oldInstance = store.getState().eventBus.identity?.instance_id;
    if (!oldInstance) throw new Error("Missing initial daemon identity");

    await user.click(screen.getByRole("button", { name: "Check for updates" }));
    expect(await screen.findByText("Version 1.1.0")).toBeVisible();
    await user.click(screen.getByRole("button", { name: "Check for updates" }));
    await waitFor(() => expect(finishOldCheck).toBeDefined());
    try {
      act(() => {
        bus.restart();
        bus.snapshot(identityKey, daemonIdentity("1.2.0"));
      });
      expect(await screen.findByText(/v1\.2\.0 .* 2 workers/)).toBeVisible();
      expect(await screen.findByText("Live")).toBeVisible();
      expect(store.getState().eventBus.identity?.instance_id).not.toBe(
        oldInstance,
      );
      expect(screen.queryByText("Version 1.1.0")).not.toBeInTheDocument();
      expect(
        screen.queryByRole("button", { name: "Install update" }),
      ).not.toBeInTheDocument();

      await act(async () => {
        const stale = await store.dispatch(
          daemonApi.endpoints.installDaemonUpdate.initiate({
            instance: oldInstance,
            version: "1.1.0",
          }),
        );
        expect(stale).toMatchObject({ error: { status: "CUSTOM_ERROR" } });
      });
      expect(installBodies).toEqual([]);
      expect(commands).not.toContain("POST /daemon/v1/update/install");

      await user.click(
        screen.getByRole("button", { name: "Check for updates" }),
      );
      expect(await screen.findByText("Version 1.3.0")).toBeVisible();
      await act(async () => {
        finishOldCheck?.();
        await Promise.all(
          store.dispatch(daemonApi.util.getRunningQueriesThunk()),
        );
      });
      expect(screen.queryByText("Version 1.1.0")).not.toBeInTheDocument();
      await user.click(screen.getByRole("button", { name: "Install update" }));
      await waitFor(() =>
        expect(installBodies).toEqual([{ version: "1.3.0" }]),
      );
    } finally {
      finishOldCheck?.();
    }
  });

  it("restarts only after explicit confirmation for the connected daemon", async () => {
    server.use(
      http.post("*/daemon/v1/restart", () =>
        HttpResponse.json({ success: true, restarting: true }),
      ),
    );
    const { bus, user } = renderPage();
    await screen.findByText("Live");
    await user.click(screen.getByRole("button", { name: "Restart daemon" }));
    expect(commands).toEqual([]);
    await user.click(screen.getByRole("button", { name: "Cancel" }));
    expect(commands).toEqual([]);
    await user.click(screen.getByRole("button", { name: "Restart daemon" }));
    act(() => bus.restart());
    await waitFor(() =>
      expect(
        screen.queryByRole("button", { name: "Confirm restart" }),
      ).not.toBeInTheDocument(),
    );
    expect(await screen.findByText("Live")).toBeVisible();
    expect(commands).toEqual([]);
    await user.click(screen.getByRole("button", { name: "Restart daemon" }));
    await user.click(screen.getByRole("button", { name: "Confirm restart" }));
    expect(await screen.findByText("Daemon is restarting…")).toBeVisible();
    expect(commands).toEqual(["POST /daemon/v1/restart"]);
  });

  it("does not show an old restart reply or block restart on the new daemon", async () => {
    let release: (() => void) | undefined;
    server.use(
      http.post("*/daemon/v1/restart", async () => {
        await new Promise<void>((resolve) => {
          release = resolve;
        });
        return HttpResponse.json({ success: true, restarting: true });
      }),
    );
    const { bus, store, user } = renderPage();
    await screen.findByText("Live");
    const previous = store.getState().eventBus.identity?.instance_id;
    await user.click(screen.getByRole("button", { name: "Restart daemon" }));
    await user.click(screen.getByRole("button", { name: "Confirm restart" }));
    await waitFor(() => expect(release).toBeDefined());
    try {
      act(() => bus.restart());
      await waitFor(() =>
        expect(store.getState().eventBus.identity?.instance_id).not.toBe(
          previous,
        ),
      );
      await screen.findByText("Live");
      expect(
        screen.getByRole("button", { name: "Restart daemon" }),
      ).toBeEnabled();
      await act(async () => {
        release?.();
        await Promise.all(
          store.dispatch(daemonApi.util.getRunningMutationsThunk()),
        );
      });
      expect(
        screen.queryByText("Daemon is restarting…"),
      ).not.toBeInTheDocument();
      expect(commands).toEqual(["POST /daemon/v1/restart"]);
    } finally {
      release?.();
    }
  });

  it("requires typed confirmation before shutting down", async () => {
    let shutdownBody: unknown = null;
    server.use(
      http.post("*/daemon/v1/shutdown", async ({ request }) => {
        shutdownBody = await request.json();
        return HttpResponse.json({ success: true });
      }),
    );
    const { user } = renderPage();
    const shutdownButton = await screen.findByRole("button", {
      name: "Shutdown daemon",
    });

    expect(shutdownButton).toBeDisabled();
    await user.type(
      screen.getByRole("textbox", { name: "Shutdown confirmation" }),
      "shutdown",
    );
    expect(shutdownButton).toBeEnabled();
    await user.click(shutdownButton);

    await waitFor(() => {
      expect(shutdownBody).toEqual({ reason: "dashboard_settings_shutdown" });
    });
    expect(
      screen.getByRole("link", { name: "Open legacy picker" }),
    ).toHaveAttribute("href", "/picker");
  });
});
