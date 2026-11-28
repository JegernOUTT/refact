import type { act as DomAct } from "react-dom/test-utils";
import { afterEach, describe, expect, it, vi } from "vitest";
import { http, HttpResponse } from "msw";
import { act as rtlAct } from "@testing-library/react";
import { coreBusFixture } from "../../__tests__/coreBusFixture";
import type { AppStore } from "../../app/store";
import {
  startEventBus,
  stopEventBus,
} from "../../services/refact/eventBus/store";

const act = rtlAct as typeof DomAct;

import type {
  PerformanceAggregate,
  PerformanceTelemetryResponse,
  TrajectorySettingsResponse,
} from "../../services/refact/performance";
import { server } from "../../utils/mockServer";
import { render, screen, waitFor, within } from "../../utils/test-utils";
import { formatBytes, formatDurationUs } from "./performanceFormatters";
import { PerformancePage } from "./PerformancePage";

const configState = {
  config: {
    apiKey: null,
    host: "web" as const,
    lspPort: 8123,
    lspUrl: "http://127.0.0.1:8123",
    themeProps: { appearance: "dark" as const },
  },
};

function aggregate(overrides: Partial<PerformanceAggregate> = {}) {
  return {
    component: "tool.runtime",
    sample_count: 7,
    success_count: 6,
    failure_count: 1,
    skipped_count: 0,
    min_us: 200,
    max_us: 2_000_000,
    p50_us: 1_500,
    p95_us: 2_000_000,
    p99_us: 900,
    last_sample_at_ms: 1_700_000_000_000,
    size_bytes_sum: 1_572_864,
    item_count_sum: 4,
    batch_size_sum: 2,
    ...overrides,
  };
}

function telemetry(
  enabled: boolean,
  components: PerformanceAggregate[] = [aggregate()],
): PerformanceTelemetryResponse {
  const rollup = aggregate({ component: null });
  return {
    schema_version: 1,
    enabled,
    collection_started_at_ms: 1_700_000_000_000,
    uptime_ms: 3_900_000,
    components,
    rollups: {
      advancement: rollup,
      tool_stages: rollup,
      enrichment_stages: rollup,
      index_watcher_amplification: {
        aggregate: rollup,
        trajectory_index_reads_per_listing_call: 1.25,
        calls_by_caller: [
          ["sidebar", 3],
          ["search", 1],
        ],
        watcher_rebuilds_per_commit: 0.5,
      },
    },
    rollout_switches: {
      trajectory_writer_enabled: true,
    },
  };
}

function trajectorySettings(): TrajectorySettingsResponse {
  const config = {
    session_idle_timeout_secs: 1800,
    trajectory_writer_enabled: true,
  };
  return {
    config,
    current: config,
    defaults: config,
    fields: [
      {
        name: "session_idle_timeout_secs",
        value_type: "integer",
        minimum: 60,
        maximum: 86400,
        apply_mode: "live",
      },
      {
        name: "trajectory_writer_enabled",
        value_type: "boolean",
        apply_mode: "restart_required",
      },
    ],
  };
}

const stores: AppStore[] = [];
const telemetryFrame = (payload: PerformanceTelemetryResponse) => ({
  topic: "metrics.overview" as const,
  variant: "telemetry",
  payload,
});

function setupTelemetry(payload: PerformanceTelemetryResponse) {
  const bus = coreBusFixture([
    telemetryFrame(payload),
    { topic: "settings.trajectory", payload: trajectorySettings() },
  ]);
  server.use(...bus.handlers);
  return bus;
}

function renderPage() {
  const view = render(<PerformancePage onBack={() => undefined} />, {
    preloadedState: configState,
  });
  stores.push(view.store);
  view.store.dispatch(startEventBus());
  return view;
}

afterEach(() => {
  for (const store of stores.splice(0)) store.dispatch(stopEventBus());
  vi.useRealTimers();
});

describe("PerformancePage", () => {
  it("shows live diagnostics while historical collection is disabled", async () => {
    const pending = {
      pending_count: 1,
      oldest_pending_age_ms: 20_000,
      unknown_age_count: 0,
    };
    setupTelemetry({
      ...telemetry(false, []),
      queue_diagnostics: {
        sampled_at_ms: 1_700_000_000_000,
        coverage: {
          sessions_total: 1,
          inspected: 1,
          skipped_busy: 0,
          skipped_budget: 0,
          partial: false,
        },
        commands: pending,
        deliveries: pending,
        question_answers: pending,
        blockers: [],
        progress: {
          oldest_queue_progress_age_ms: 1000,
          oldest_chat_progress_age_ms: 2000,
          unknown_queue_progress_sessions: 0,
          unknown_chat_progress_sessions: 0,
        },
        accepted_waiting_first_output: pending,
        phases: [{ phase: "request_preparing", ...pending }],
      },
    });
    renderPage();
    expect(
      await screen.findByText("Telemetry collection is disabled"),
    ).toBeInTheDocument();
    expect(
      screen.getByText("Accepted messages awaiting first output"),
    ).toBeInTheDocument();
    expect(screen.getByText("Request preparation")).toBeInTheDocument();
    expect(screen.getAllByText("Oldest age: 20 s").length).toBeGreaterThan(0);
  });

  it("renders aggregate groups and readable percentile and unit values", async () => {
    setupTelemetry(telemetry(true));

    renderPage();

    expect(
      (await screen.findAllByText("Tool · Runtime")).length,
    ).toBeGreaterThan(0);
    expect(screen.getAllByText("1.5 ms").length).toBeGreaterThan(0);
    expect(screen.getAllByText("2 s").length).toBeGreaterThan(0);
    expect(
      screen.getAllByText("1.5 MB · 4 items · 2 batch items").length,
    ).toBeGreaterThan(0);
    expect(screen.getByText("Chat advancement")).toBeInTheDocument();
    expect(
      screen.getByText("Trajectory persistence / index"),
    ).toBeInTheDocument();
    expect(screen.getByText("Watcher / index")).toBeInTheDocument();
    expect(screen.getByText("Index reads / listing call")).toBeInTheDocument();
    expect(screen.getByText("sidebar: 3 · search: 1")).toBeInTheDocument();
    expect(screen.queryByText(/vecdb/i)).not.toBeInTheDocument();
    expect(screen.getByText("Automatic enrichment")).toBeInTheDocument();
    await screen.findByRole("switch", { name: "Trajectory writer enabled" });
    const rollouts = screen.getByRole("heading", {
      name: "Rollout switches",
    }).parentElement;
    if (!rollouts) throw new Error("Rollout switches section is missing");
    const writer = within(rollouts)
      .getByText("Trajectory writer enabled")
      .closest("li");
    if (!writer) throw new Error("Trajectory writer rollout is missing");
    expect(within(writer).getByText("On")).toBeInTheDocument();
  });

  it("enables disabled collection and renders the pushed snapshot", async () => {
    const bus = setupTelemetry(telemetry(false, []));
    let updatePayload: unknown = null;
    server.use(
      http.post("*/v1/performance/telemetry", async ({ request }) => {
        updatePayload = await request.json();
        bus.push(telemetryFrame(telemetry(true, [])));
        return HttpResponse.json({ schema_version: 1, enabled: true });
      }),
    );
    const { user } = renderPage();

    expect(
      await screen.findByText("Telemetry collection is disabled"),
    ).toBeInTheDocument();
    await user.click(
      screen.getAllByRole("button", { name: "Enable collection" })[0],
    );

    await waitFor(() => expect(updatePayload).toEqual({ enabled: true }));
    expect(
      await screen.findByText("No telemetry samples yet"),
    ).toBeInTheDocument();
    expect(screen.getByText("Enabled")).toBeInTheDocument();
  });

  it("disables enabled collection and renders the pushed snapshot", async () => {
    const bus = setupTelemetry(telemetry(true, []));
    let updatePayload: unknown = null;
    server.use(
      http.post("*/v1/performance/telemetry", async ({ request }) => {
        updatePayload = await request.json();
        bus.push(telemetryFrame(telemetry(false, [])));
        return HttpResponse.json({ schema_version: 1, enabled: false });
      }),
    );
    const { user } = renderPage();

    await user.click(
      await screen.findByRole("button", { name: "Disable collection" }),
    );

    await waitFor(() => expect(updatePayload).toEqual({ enabled: false }));
    expect(
      await screen.findByText("Telemetry collection is disabled"),
    ).toBeInTheDocument();
  });

  it("resets telemetry and clears the aggregate view", async () => {
    const bus = setupTelemetry(telemetry(true));
    let resetRequests = 0;
    server.use(
      http.post("*/v1/performance/telemetry/reset", () => {
        resetRequests += 1;
        bus.push(telemetryFrame(telemetry(true, [])));
        return HttpResponse.json({
          schema_version: 1,
          reset: true,
          enabled: true,
        });
      }),
    );
    const { user } = renderPage();

    expect(
      (await screen.findAllByText("Tool · Runtime")).length,
    ).toBeGreaterThan(0);
    await user.click(screen.getByRole("button", { name: "Reset" }));

    await waitFor(() => expect(resetRequests).toBe(1));
    expect(
      await screen.findByText("No telemetry samples yet"),
    ).toBeInTheDocument();
  });

  it("renders explicit empty and error states", async () => {
    const bus = setupTelemetry(telemetry(true, []));
    renderPage();
    expect(
      await screen.findByText("No telemetry samples yet"),
    ).toBeInTheDocument();
    act(() =>
      bus.push({
        topic: "metrics.overview",
        variant: "telemetry",
        type: "unavailable",
        payload: { code: "unavailable" },
      }),
    );
    const error = await screen.findByText("Performance telemetry unavailable");
    expect(error).toBeInTheDocument();
  });

  it("re-snapshots explicitly but issues no recurring telemetry requests over five visible minutes", async () => {
    const bus = setupTelemetry(telemetry(false, []));
    const legacy = vi.fn(() => new HttpResponse(null, { status: 404 }));
    server.use(http.get("*/v1/performance/telemetry", legacy));
    const { user } = renderPage();
    expect(
      await screen.findByText("Telemetry collection is disabled"),
    ).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Refresh" }));
    await waitFor(() =>
      expect(
        bus.controls.some(
          (control) =>
            control.reset?.some(
              ({ topic, scope }) =>
                topic === "metrics.overview" &&
                scope.kind === "project" &&
                scope.variant === "telemetry",
            ),
        ),
      ).toBe(true),
    );
    const initialControls = bus.controls.length;
    vi.useFakeTimers();
    for (let step = 0; step < 20; step += 1) {
      await act(async () => {
        bus.heartbeat();
        await vi.advanceTimersByTimeAsync(15_000);
      });
    }
    expect(legacy).not.toHaveBeenCalled();
    expect(bus.requests).toHaveLength(1);
    expect(bus.controls).toHaveLength(initialControls);
  });
});

describe("performance formatters", () => {
  it("formats duration and byte values with readable units", () => {
    expect(formatDurationUs(900)).toBe("900 µs");
    expect(formatDurationUs(1_500)).toBe("1.5 ms");
    expect(formatDurationUs(2_000_000)).toBe("2 s");
    expect(formatBytes(1_572_864)).toBe("1.5 MB");
  });
});
