import { http, HttpResponse } from "msw";
import { beforeEach, describe, expect, it } from "vitest";

import {
  daemonEventBus,
  daemonKey,
  projectKey,
} from "../../../__fixtures__/daemonEventBus";
import { setUpStore } from "../../../app/store";
import type {
  DaemonProjectWorker,
  DaemonWorker,
} from "../../../services/refact/daemon";
import type { CronTask } from "../../../services/refact/schedulerApi";
import { server } from "../../../utils/mockServer";
import { render, screen, waitFor, within } from "../../../utils/test-utils";
import { HomePage, WIZARD_DONE_KEY } from "./HomePage";

const config = {
  apiKey: "",
  host: "web" as const,
  lspPort: 8488,
  lspUrl: "https://daemon.example.test",
  surface: "dashboard" as const,
  themeProps: {},
};

type WorkerRow = Omit<DaemonWorker, "state"> & {
  state: DaemonProjectWorker["state"];
  log_path: string;
};

function worker(
  projectId: string,
  state: WorkerRow["state"],
  extra: Partial<WorkerRow> = {},
): WorkerRow {
  return {
    project_id: projectId,
    slug: projectId,
    root: `/work/${projectId}`,
    root_exists: true,
    pinned: false,
    last_active_ms: 1,
    state,
    pid: state === "ready" ? 10 : null,
    rss_bytes: null,
    cpu_percent: null,
    uptime_secs: null,
    log_path: `/logs/worker-${projectId}.log`,
    http_port: state === "ready" ? 8001 : null,
    lsp_port: state === "ready" ? 9001 : null,
    lsp_clients: 0,
    busy_chats: 0,
    exec_running: 0,
    live_proxy_streams: 0,
    cron_next_fire_ms: null,
    idle_deadline_ms: null,
    last_status_report_ms: 1,
    last_error: null,
    ...extra,
  };
}

const workersKey = daemonKey("daemon.workers");
const liveChatsKey = daemonKey("daemon.live_chats");
const emptyChats = { schema_version: 1, engines: [], observations: [] };

function homeBus(workers: WorkerRow[]) {
  const bus = daemonEventBus();
  bus.snapshot(workersKey, workers);
  return bus;
}

function renderHome(bus: ReturnType<typeof homeBus>) {
  const view = render(<HomePage />, { store: setUpStore({ config }) });
  bus.start(view.store);
  return view;
}

function liveSnapshot(projectId: string, title: string) {
  const engineId = `managed:${projectId}`;
  return {
    schema_version: 1,
    engines: [
      {
        id: engineId,
        kind: "managed",
        label: projectId,
        project_id: projectId,
        root: `/work/${projectId}`,
        state: "ready",
        instance_id: "worker-instance",
        http_port: 8001,
        observe_only: false,
        log_stream: false,
        logs_unavailable_reason: "explicit download only",
        observed_at_ms: null,
        error: null,
      },
    ],
    observations: [
      {
        engine_id: engineId,
        status: "available",
        coverage: "loaded_sessions",
        observed_at_ms: null,
        error: null,
        chats: [
          {
            id: "chat-1",
            title,
            updated_at_ms: Date.now(),
            session_state: "idle",
            recovery_state: null,
            schedule_count: 0,
            paused_schedule_count: 0,
          },
        ],
      },
    ],
  };
}

function providerReadiness(configured: boolean) {
  return {
    providers: [
      {
        name: "openai",
        base_provider: "openai",
        enabled: configured,
        has_credentials: configured,
        status: configured ? "active" : "not_configured",
      },
    ],
  };
}

function failedCron(id: string, description: string): CronTask {
  return {
    id,
    cron: "* * * * *",
    human_schedule: "Every minute",
    description,
    prompt: "Run checks",
    recurring: true,
    durable: true,
    next_fire_at_ms: 1,
    fire_count: 1,
    created_at_ms: 1,
    enabled: true,
    paused: false,
    trigger_kind: "cron",
    tz: null,
    every_ms: null,
    at_ms: null,
    last_status: "failed",
    last_error: "tests failed",
    recent_runs: [],
    action_kind: "agent_turn",
    delivery_kind: "chat",
    chat_id: null,
    target: "isolated",
    isolated: true,
  };
}

describe("Dashboard Home", () => {
  beforeEach(() => {
    window.localStorage.clear();
  });

  it("shows the first wizard step with widgets below on a fresh daemon", async () => {
    const bus = homeBus([]);
    bus.snapshot(liveChatsKey, emptyChats);
    renderHome(bus);

    expect(
      await screen.findByRole("heading", {
        name: "Bring your first project into Refact",
      }),
    ).toBeInTheDocument();
    expect(screen.getByText("Step 1 of 3")).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Dismiss setup" }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Skip setup" }),
    ).toBeInTheDocument();
    expect(await screen.findByText("No recent chats yet")).toBeInTheDocument();
    expect(await screen.findByText("All clear")).toBeInTheDocument();
    expect(
      screen.getByRole("heading", { name: "Quick actions" }),
    ).toBeInTheDocument();
  });

  it("shows the provider pointer for a ready worker with no configured providers", async () => {
    window.localStorage.setItem(WIZARD_DONE_KEY, "true");
    const bus = homeBus([worker("refact", "ready")]);
    bus.snapshot(liveChatsKey, emptyChats);
    bus.snapshot(
      projectKey("provider.readiness", "refact"),
      providerReadiness(false),
    );
    bus.snapshot(projectKey("scheduler.cron", "refact"), []);
    const view = renderHome(bus);

    await view.user.click(await screen.findByRole("button", { name: "Setup" }));

    expect(
      await screen.findByRole("heading", { name: "Set up a provider" }),
    ).toBeInTheDocument();
    expect(screen.getByText("Step 2 of 3")).toBeInTheDocument();
    expect(
      screen.getByRole("link", { name: "Open provider setup" }),
    ).toHaveAttribute("href", "/p/refact/?page=providers");
  });

  it("auto-completes setup for established installs without a ready worker", async () => {
    const bus = homeBus([
      worker("stopped", "stopped"),
      worker("starting", "starting"),
      worker("crashed", "crashed"),
    ]);
    bus.snapshot(liveChatsKey, emptyChats);
    renderHome(bus);

    await waitFor(() =>
      expect(window.localStorage.getItem(WIZARD_DONE_KEY)).toBe("true"),
    );
    expect(screen.queryByText("First-run setup")).not.toBeInTheDocument();
    expect(await screen.findByText("No recent chats yet")).toBeInTheDocument();
    expect(
      screen.getByRole("heading", { name: "Needs attention" }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("heading", { name: "Quick actions" }),
    ).toBeInTheDocument();
  });

  it("auto-completes setup when chats exist without configured providers", async () => {
    const bus = homeBus([worker("refact", "ready")]);
    bus.snapshot(liveChatsKey, liveSnapshot("refact", "Ship the release"));
    bus.snapshot(
      projectKey("provider.readiness", "refact"),
      providerReadiness(false),
    );
    bus.snapshot(projectKey("scheduler.cron", "refact"), []);
    renderHome(bus);

    await waitFor(() =>
      expect(window.localStorage.getItem(WIZARD_DONE_KEY)).toBe("true"),
    );
    expect(screen.queryByText("First-run setup")).not.toBeInTheDocument();
    expect(await screen.findByText("Ship the release")).toBeInTheDocument();
  });

  it("renders populated widgets from ready projects and keeps unobserved coverage explicit", async () => {
    window.localStorage.setItem(WIZARD_DONE_KEY, "true");
    const bus = homeBus([
      worker("ready", "ready", { last_active_ms: 100 }),
      worker("crashed", { failed: { reason: "worker failed" } }),
    ]);
    bus.snapshot(liveChatsKey, liveSnapshot("ready", "Fix dashboard"));
    bus.snapshot(projectKey("scheduler.cron", "ready"), [
      failedCron("cron-1", "Nightly checks"),
    ]);
    bus.snapshot(projectKey("scheduler.cron", "crashed"), [
      failedCron("cron-2", "Offline checks"),
    ]);
    bus.snapshot(
      projectKey("provider.readiness", "ready"),
      providerReadiness(true),
    );
    const view = renderHome(bus);

    expect(await screen.findByText("Fix dashboard")).toBeInTheDocument();
    expect(
      await screen.findByText("crashed worker crashed"),
    ).toBeInTheDocument();
    expect(screen.getByText("Nightly checks failed")).toBeInTheDocument();
    expect(screen.queryByText("Offline checks failed")).not.toBeInTheDocument();
    expect(
      screen.queryByText("Daemon update available"),
    ).not.toBeInTheDocument();
    expect(
      screen.getByText(/Scheduled-run health is unavailable/),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Add project" }),
    ).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Setup" })).toBeInTheDocument();

    await view.user.click(
      screen.getByRole("button", { name: /^Nightly checks failed\b/ }),
    );
    expect(view.store.getState().daemonDashboard.navigation.page).toBe(
      "scheduler",
    );
    await view.user.click(screen.getByRole("button", { name: "Setup" }));
    expect(
      await screen.findByRole("heading", { name: "Your workspace is ready" }),
    ).toBeInTheDocument();
    expect(window.localStorage.getItem(WIZARD_DONE_KEY)).toBeNull();
  });

  it("renders friendly widget empty states with no projects", async () => {
    window.localStorage.setItem(WIZARD_DONE_KEY, "true");
    const bus = homeBus([]);
    bus.snapshot(liveChatsKey, emptyChats);
    renderHome(bus);

    expect(await screen.findByText("No recent chats yet")).toBeInTheDocument();
    expect(await screen.findByText("All clear")).toBeInTheDocument();
  });

  it("keeps loaded chats across worker updates and replaces them on a new chat snapshot without fetching passive REST routes", async () => {
    window.localStorage.setItem(WIZARD_DONE_KEY, "true");
    const reads: string[] = [];
    const recordRead = ({ request }: { request: Request }) => {
      reads.push(new URL(request.url).pathname);
      return new HttpResponse(null, { status: 410 });
    };
    server.use(
      http.get("*/p/:projectId/*", recordRead),
      http.get("*/daemon/v1/workers", recordRead),
      http.get("*/daemon/v1/chats/live", recordRead),
      http.get("*/daemon/v1/update/check", recordRead),
    );
    const ready = worker("ready", "ready");
    const stopped = worker("stopped", "stopped");
    const bus = homeBus([ready, stopped]);
    bus.snapshot(projectKey("scheduler.cron", "ready"), []);
    bus.snapshot(liveChatsKey, liveSnapshot("ready", "Initial chat"));
    renderHome(bus);

    expect(await screen.findByText("Initial chat")).toBeInTheDocument();
    bus.snapshot(workersKey, [ready, { ...stopped, last_active_ms: 2 }]);
    bus.snapshot(projectKey("scheduler.cron", "ready"), [
      failedCron("cron-1", "Nightly checks"),
    ]);
    expect(
      await screen.findByText("Nightly checks failed"),
    ).toBeInTheDocument();
    expect(screen.getByText("Initial chat")).toBeInTheDocument();

    bus.snapshot(liveChatsKey, liveSnapshot("ready", "Refreshed chat"));
    expect(await screen.findByText("Refreshed chat")).toBeInTheDocument();
    expect(screen.queryByText("Initial chat")).not.toBeInTheDocument();
    expect(reads).toEqual([]);
  });

  it("shows loading until the first passive chat snapshot arrives", async () => {
    window.localStorage.setItem(WIZARD_DONE_KEY, "true");
    const bus = homeBus([worker("ready", "ready")]);
    bus.snapshot(projectKey("scheduler.cron", "ready"), []);
    renderHome(bus);

    expect(
      await screen.findByText("Loading recent chats…"),
    ).toBeInTheDocument();
    expect(screen.queryByText("No recent chats yet")).not.toBeInTheDocument();
    bus.snapshot(liveChatsKey, liveSnapshot("ready", "Loaded chat"));
    expect(await screen.findByText("Loaded chat")).toBeInTheDocument();
    expect(screen.queryByText("Loading recent chats…")).not.toBeInTheDocument();
  });

  it("reuses the add project dialog from Quick actions", async () => {
    window.localStorage.setItem(WIZARD_DONE_KEY, "true");
    server.use(
      http.post("https://daemon.example.test/daemon/v1/fs/browse", () =>
        HttpResponse.json({
          path: "/home",
          parent: "/",
          dirs: [],
          can_open: true,
          truncated: false,
        }),
      ),
    );
    const bus = homeBus([]);
    bus.snapshot(liveChatsKey, emptyChats);
    const view = renderHome(bus);
    await view.user.click(
      await screen.findByRole("button", { name: "Add project" }),
    );

    expect(await screen.findByRole("dialog")).toBeInTheDocument();
    expect(
      within(screen.getByRole("dialog")).getByLabelText("Project path"),
    ).toBeInTheDocument();
  });
});
