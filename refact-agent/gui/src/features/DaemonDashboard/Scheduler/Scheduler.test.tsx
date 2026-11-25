import { http, HttpResponse } from "msw";
import { describe, expect, it } from "vitest";

import {
  daemonEventBus,
  daemonKey,
  projectKey,
} from "../../../__fixtures__/daemonEventBus";
import { setUpStore } from "../../../app/store";
import type { DaemonWorker } from "../../../services/refact/daemon";
import type { CronTask } from "../../../services/refact/schedulerApi";
import { server } from "../../../utils/mockServer";
import { render, screen, waitFor, within } from "../../../utils/test-utils";
import { SchedulerPage } from "./SchedulerPage";

HTMLElement.prototype.hasPointerCapture = () => false;

const BASE = "https://daemon.example.test";

const config = {
  apiKey: "",
  host: "web" as const,
  lspPort: 8488,
  lspUrl: BASE,
  surface: "dashboard" as const,
  themeProps: {},
};

function worker(
  projectId: string,
  state: string,
  extra: Partial<DaemonWorker> = {},
): DaemonWorker {
  return {
    project_id: projectId,
    slug: projectId,
    root: `/work/${projectId}`,
    pinned: false,
    last_active_ms: 1,
    state,
    pid: state === "ready" ? 10 : null,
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

function cron(id: string, description: string): CronTask {
  return {
    id,
    cron: "7 * * * *",
    human_schedule: "Hourly at :07",
    description,
    prompt: "Run checks",
    recurring: true,
    durable: true,
    next_fire_at_ms: Date.now() + 60_000,
    fire_count: 3,
    created_at_ms: 1,
    enabled: true,
    paused: false,
    trigger_kind: "cron",
    tz: null,
    every_ms: null,
    at_ms: null,
    last_status: "fired",
    last_error: null,
    recent_runs: [],
    action_kind: "agent_turn",
    delivery_kind: "chat",
    chat_id: null,
    target: "isolated",
    isolated: true,
  };
}

function schedulerBus(workers: DaemonWorker[]) {
  const bus = daemonEventBus();
  bus.snapshot(daemonKey("daemon.identity"), {
    kind: "daemon",
    instance_id: "scheduler-test-daemon",
    pid: 1,
    version: "1.0.0",
    port: 8488,
    started_at_ms: 1,
    executable_sha256: null,
  });
  bus.snapshot(daemonKey("daemon.workers"), workers);
  bus.snapshot(daemonKey("daemon.scheduler"), {
    enabled: true,
    jobs: 2,
    next_wake_ms: Date.now() + 42_000,
  });
  return bus;
}

function renderScheduler(bus: ReturnType<typeof schedulerBus>) {
  const view = render(<SchedulerPage />, { store: setUpStore({ config }) });
  bus.start(view.store);
  return view;
}

describe("Dashboard Scheduler", () => {
  it("groups scoped job projections for ready workers and does not show stopped jobs", async () => {
    const bus = schedulerBus([
      worker("alpha", "ready", { cron_next_fire_ms: Date.now() + 60_000 }),
      worker("beta", "ready"),
      worker("stopped-project", "stopped"),
    ]);
    bus.snapshot(projectKey("scheduler.cron", "alpha"), [
      cron("cron-a", "Alpha nightly"),
    ]);
    bus.snapshot(projectKey("scheduler.cron", "beta"), [
      cron("cron-b", "Beta cleanup"),
    ]);
    bus.snapshot(projectKey("scheduler.cron", "stopped-project"), [
      cron("cron-c", "Stopped job"),
    ]);
    renderScheduler(bus);

    expect(await screen.findByText("Alpha nightly")).toBeInTheDocument();
    expect(screen.getByText("Beta cleanup")).toBeInTheDocument();
    expect(screen.getByText("alpha")).toBeInTheDocument();
    expect(screen.getByText("beta")).toBeInTheDocument();
    expect(screen.getByText(/daemon wake/)).toBeInTheDocument();
    expect(screen.getByText("stopped-project")).toBeInTheDocument();
    expect(screen.queryByText("Stopped job")).not.toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Wake to view" }),
    ).toBeInTheDocument();
  });

  it("renders the cron clock header from the daemon scheduler snapshot", async () => {
    const bus = schedulerBus([worker("alpha", "ready")]);
    bus.snapshot(projectKey("scheduler.cron", "alpha"), []);
    renderScheduler(bus);

    const clock = await screen.findByTestId("scheduler-clock");
    expect(clock).toHaveTextContent(/Clock on · 2 jobs · next wake in \d+s/);
  });

  it("targets the owning project prefix for run-now, pause, and delete", async () => {
    const mutationUrls: string[] = [];
    const bus = schedulerBus([
      worker("alpha", "ready"),
      worker("beta", "ready"),
    ]);
    bus.snapshot(projectKey("scheduler.cron", "alpha"), [
      cron("cron-a", "Alpha nightly"),
    ]);
    bus.snapshot(projectKey("scheduler.cron", "beta"), [
      cron("cron-b", "Beta cleanup"),
    ]);
    server.use(
      http.post(
        `${BASE}/p/:projectId/v1/scheduler/cron/:id/run`,
        ({ request }) => {
          mutationUrls.push(`POST ${new URL(request.url).pathname}`);
          return HttpResponse.json({ id: "cron-b", triggered: true });
        },
      ),
      http.patch(
        `${BASE}/p/:projectId/v1/scheduler/cron/:id`,
        ({ request }) => {
          mutationUrls.push(`PATCH ${new URL(request.url).pathname}`);
          return HttpResponse.json({
            id: "cron-a",
            updated: true,
            human_schedule: "Hourly at :07",
          });
        },
      ),
      http.delete(
        `${BASE}/p/:projectId/v1/scheduler/cron/:id`,
        ({ request }) => {
          mutationUrls.push(`DELETE ${new URL(request.url).pathname}`);
          return HttpResponse.json({ removed: true });
        },
      ),
    );

    const view = renderScheduler(bus);

    const betaRow = (await screen.findByText("Beta cleanup")).closest("li");
    expect(betaRow).not.toBeNull();
    await view.user.click(
      within(betaRow as HTMLElement).getByRole("button", { name: "Run now" }),
    );
    await waitFor(() =>
      expect(mutationUrls).toContain(
        "POST /p/beta/v1/scheduler/cron/cron-b/run",
      ),
    );

    const alphaRow = screen.getByText("Alpha nightly").closest("li");
    await view.user.click(
      within(alphaRow as HTMLElement).getByRole("button", { name: "Pause" }),
    );
    await waitFor(() =>
      expect(mutationUrls).toContain("PATCH /p/alpha/v1/scheduler/cron/cron-a"),
    );
    await waitFor(() =>
      expect(
        within(alphaRow as HTMLElement).getByRole("button", { name: "Delete" }),
      ).toBeEnabled(),
    );

    await view.user.click(
      within(alphaRow as HTMLElement).getByRole("button", { name: "Delete" }),
    );
    await waitFor(() =>
      expect(mutationUrls).toContain(
        "DELETE /p/alpha/v1/scheduler/cron/cron-a",
      ),
    );
  });

  it("creates a job against the selected project and waits for its scoped list update", async () => {
    const createdBodies: { projectId: string; prompt?: string }[] = [];
    const bus = schedulerBus([
      worker("alpha", "stopped"),
      worker("beta", "ready"),
    ]);
    const betaCronKey = projectKey("scheduler.cron", "beta");
    bus.snapshot(betaCronKey, []);
    server.use(
      http.post(
        `${BASE}/p/:projectId/v1/scheduler/cron`,
        async ({ params, request }) => {
          const body = (await request.json()) as { prompt?: string };
          createdBodies.push({
            projectId: String(params.projectId),
            prompt: body.prompt,
          });
          return HttpResponse.json({
            id: "new-cron",
            human_schedule: "Hourly at :07",
            recurring: true,
            durable: false,
            action_kind: "agent_turn",
            delivery_kind: "chat",
          });
        },
      ),
    );

    const view = renderScheduler(bus);

    const newJob = screen.getByRole("button", { name: "New job" });
    await waitFor(() => expect(newJob).toBeEnabled());
    await view.user.click(newJob);
    const dialog = await screen.findByRole("dialog");

    expect(
      within(dialog).getByRole("combobox", { name: "Project" }),
    ).toHaveTextContent("beta");

    await view.user.type(
      within(dialog).getByRole("textbox", { name: "Prompt" }),
      "Nightly summary",
    );
    await view.user.click(
      within(dialog).getByRole("switch", { name: "Isolated session" }),
    );
    await view.user.type(
      within(dialog).getByRole("textbox", { name: "Description" }),
      "Nightly summary job",
    );
    await view.user.click(
      within(dialog).getByRole("button", { name: "Create" }),
    );

    await waitFor(() =>
      expect(createdBodies).toEqual([
        { projectId: "beta", prompt: "Nightly summary" },
      ]),
    );
    await waitFor(() => expect(dialog).not.toBeInTheDocument());
    expect(screen.queryByText("Nightly summary job")).not.toBeInTheDocument();
    bus.snapshot(betaCronKey, [cron("new-cron", "Nightly summary job")]);
    expect(await screen.findByText("Nightly summary job")).toBeInTheDocument();
  });
});
