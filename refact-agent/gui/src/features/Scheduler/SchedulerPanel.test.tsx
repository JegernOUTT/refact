import type { act as DomAct } from "react-dom/test-utils";
import { catalogEventBus } from "../../__fixtures__/catalogEventBus";
import type { AppStore } from "../../app/store";
import {
  startEventBus,
  stopEventBus,
} from "../../services/refact/eventBus/store";
import { http, HttpResponse, delay } from "msw";
import { afterEach, describe, expect, it, vi } from "vitest";
import { act as rtlAct, screen, render, waitFor } from "../../utils/test-utils";
import { server } from "../../utils/mockServer";
import { SchedulerPanel } from "./SchedulerPanel";
import type { CronTask } from "../../services/refact/schedulerApi";

const act = rtlAct as typeof DomAct;

const task: CronTask = {
  id: "cron_1",
  cron: "7 * * * *",
  human_schedule: "hourly at :07",
  description: "Hourly frog check",
  prompt: "Check frogs",
  recurring: true,
  durable: true,
  next_fire_at_ms: Date.UTC(2026, 0, 1, 9, 7),
  fire_count: 3,
  created_at_ms: Date.UTC(2026, 0, 1, 8, 0),
  enabled: true,
  paused: false,
  trigger_kind: "cron",
  tz: "UTC",
  every_ms: null,
  at_ms: null,
  last_status: "fired",
  last_error: null,
  recent_runs: [
    {
      at_ms: Date.UTC(2026, 0, 1, 8, 7),
      status: "fired",
      error: null,
    },
  ],
  action_kind: "agent_turn",
  delivery_kind: "chat",
  delivery: { kind: "chat" },
  chat_id: "chat-1",
  target: "existing_chat",
  isolated: false,
};

const webhookTask: CronTask = {
  ...task,
  id: "cron_hook",
  cron: "",
  human_schedule: "webhook",
  description: "Deploy hook",
  prompt: "",
  recurring: true,
  durable: false,
  next_fire_at_ms: 0,
  fire_count: 0,
  trigger_kind: "webhook",
  hook_id: "deploy",
  last_status: null,
  recent_runs: [],
  action_kind: "command",
  delivery_kind: "none",
  delivery: { kind: "none" },
};

const config = {
  host: "web" as const,
  lspUrl: "http://127.0.0.1:8123",
  lspPort: 8123,
  apiKey: "test",
  themeProps: {},
};

const stores: AppStore[] = [];
afterEach(() => {
  for (const store of stores.splice(0)) store.dispatch(stopEventBus());
  vi.useRealTimers();
});

function renderScheduler(tasks: CronTask[]) {
  const bus = catalogEventBus({
    "scheduler.automation": { catalog_revision: 0, definitions: [] },
    "scheduler.cron": tasks,
  });
  const view = render(<SchedulerPanel onBack={vi.fn()} embedded />, {
    preloadedState: { config },
  });
  stores.push(view.store);
  view.store.dispatch(startEventBus());
  return { ...view, bus };
}

describe("SchedulerPanel", () => {
  it("locks view changes while a definition draft is open and retains its text", async () => {
    const { user } = renderScheduler([]);
    await user.click(
      await screen.findByRole("button", { name: "New definition" }),
    );
    const draft = screen.getByRole("textbox", { name: "Definition JSON" });
    await user.clear(draft);
    await user.type(draft, "unfinished draft");
    expect(screen.getByRole("radio", { name: "Continuous" })).toBeDisabled();
    await user.click(screen.getByRole("radio", { name: "Continuous" }));
    expect(draft).toHaveValue("unfinished draft");
    await user.click(screen.getByRole("button", { name: "Cancel definition" }));
    expect(
      screen.getByRole("radio", { name: "Continuous" }),
    ).not.toBeDisabled();
  });

  it("renders webhook management from listed webhook trigger jobs", async () => {
    renderScheduler([webhookTask]);

    expect(await screen.findByText("hook_id: deploy")).toBeInTheDocument();
    expect(screen.getByText("/hooks/deploy")).toBeInTheDocument();
    expect(screen.getByText("No runs")).toBeInTheDocument();
  });

  it("catches failed delete requests and clears deleting state", async () => {
    const unhandledRejection = vi.fn();
    window.addEventListener("unhandledrejection", unhandledRejection);
    server.use(
      http.delete("*/v1/scheduler/cron/:id", async () => {
        await delay(25);
        return HttpResponse.json(
          { detail: "Cannot delete stale cron task" },
          { status: 500 },
        );
      }),
    );

    try {
      const { user } = renderScheduler([task]);

      expect(await screen.findByText("hourly at :07")).toBeInTheDocument();
      const deleteButton = screen.getByRole("button", { name: "Delete" });
      await user.click(deleteButton);

      await waitFor(() => expect(deleteButton).toBeDisabled());
      expect(await screen.findByRole("alert")).toHaveTextContent(
        "Cannot delete stale cron task",
      );
      await waitFor(() => expect(deleteButton).not.toBeDisabled());
      expect(unhandledRejection).not.toHaveBeenCalled();
    } finally {
      window.removeEventListener("unhandledrejection", unhandledRejection);
    }
  });

  it("wires pause, run-now, and edit mutations", async () => {
    const patchBodies: unknown[] = [];
    const runIds: string[] = [];
    server.use(
      http.patch("*/v1/scheduler/cron/:id", async ({ request }) => {
        patchBodies.push(await request.json());
        return HttpResponse.json({
          id: "cron_1",
          updated: true,
          human_schedule: "hourly at :07",
        });
      }),
      http.post("*/v1/scheduler/cron/:id/run", ({ params }) => {
        runIds.push(String(params.id));
        return HttpResponse.json({ id: "cron_1", triggered: true });
      }),
    );

    const { user } = renderScheduler([task]);

    expect(await screen.findByText("hourly at :07")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Pause" }));
    await waitFor(() => expect(patchBodies).toContainEqual({ enabled: false }));

    await user.click(screen.getByRole("button", { name: "Run now" }));
    await waitFor(() => expect(runIds).toContain("cron_1"));

    await user.click(screen.getByRole("button", { name: "Edit" }));
    await user.clear(screen.getByLabelText("Edit description"));
    await user.type(screen.getByLabelText("Edit description"), "Updated frogs");
    await user.clear(screen.getByLabelText("Edit cron expression"));
    await user.type(
      screen.getByLabelText("Edit cron expression"),
      "*/15 * * * *",
    );
    await user.clear(screen.getByLabelText("Edit timezone"));
    await user.type(screen.getByLabelText("Edit timezone"), "Asia/Tokyo");
    await user.click(screen.getByRole("button", { name: "Save" }));

    await waitFor(() => {
      expect(patchBodies).toContainEqual({
        description: "Updated frogs",
        cron: "*/15 * * * *",
        tz: "Asia/Tokyo",
      });
    });
  });
  it("renders an external schedule update and makes no recurring requests across five minutes", async () => {
    const legacy = vi.fn(() => new HttpResponse(null, { status: 404 }));
    server.use(
      http.get("*/v1/scheduler/cron", legacy),
      http.get("*/v1/scheduler/automation", legacy),
      http.get("*/v1/scheduler/credentials/", legacy),
    );
    const { bus } = renderScheduler([task]);
    expect(await screen.findByText("hourly at :07")).toBeInTheDocument();
    expect(
      await screen.findByRole("button", { name: "New definition" }),
    ).toBeEnabled();
    act(() => bus.update("scheduler.cron", [webhookTask], "snapshot"));
    expect(await screen.findByText("hook_id: deploy")).toBeInTheDocument();
    const controls = bus.controls.length;
    vi.useFakeTimers();
    for (let step = 0; step < 20; step += 1) {
      await act(async () => {
        bus.heartbeat();
        await vi.advanceTimersByTimeAsync(15_000);
      });
    }
    expect(legacy).not.toHaveBeenCalled();
    expect(bus.opens).toHaveLength(1);
    expect(bus.controls).toHaveLength(controls);
  });
});
