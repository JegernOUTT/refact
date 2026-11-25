import { act } from "react-dom/test-utils";
import { describe, expect, it } from "vitest";

import { setUpStore } from "../../../app/store";
import type {
  DaemonEvent,
  DaemonWorker,
} from "../../../services/refact/daemon";
import {
  daemonEventBus,
  daemonKey,
  projectKey,
} from "../../../__fixtures__/daemonEventBus";
import { render, screen, waitFor } from "../../../utils/test-utils";
import { navigateDashboard } from "../dashboardSlice";
import { ActivityPage } from "./ActivityPage";
import { filterDaemonEvents, timelineFollowAfterScroll } from "./activityState";

function daemonEvent(
  seq: number,
  kind: string,
  projectId: string | null,
  payload: unknown = undefined,
): DaemonEvent {
  return {
    seq: String(seq),
    ts_ms: seq,
    kind,
    project_id: projectId,
    payload: payload ?? { seq },
  };
}

describe("Activity timeline state", () => {
  const events = [
    daemonEvent(1, "worker_started", "p1"),
    daemonEvent(2, "worker_stopped", "p2"),
    daemonEvent(3, "worker_started", "p2"),
  ];

  it("filters the event ring by selected kinds and project", () => {
    expect(
      filterDaemonEvents(events, new Set(["worker_started"]), "p2"),
    ).toEqual([events[2]]);
    expect(filterDaemonEvents(events, new Set(), null)).toEqual(events);
  });

  it("keeps follow pinned at the top and disables it after manual scroll", () => {
    expect(timelineFollowAfterScroll(true, 0)).toBe(true);
    expect(timelineFollowAfterScroll(true, 12)).toBe(false);
    expect(timelineFollowAfterScroll(false, 0)).toBe(false);
  });
});

const dashboardConfig = {
  apiKey: "",
  host: "web" as const,
  lspPort: 8488,
  lspUrl: "http://127.0.0.1:8488",
  surface: "dashboard" as const,
  themeProps: {},
};

function daemonWorker(projectId: string, slug: string): DaemonWorker {
  return {
    project_id: projectId,
    slug,
    root: `/tmp/${slug}`,
    pinned: false,
    last_active_ms: null,
    state: "running",
    pid: null,
    http_port: null,
    lsp_port: null,
    lsp_clients: 0,
    busy_chats: 0,
    exec_running: 0,
    live_proxy_streams: 0,
    cron_next_fire_ms: null,
    idle_deadline_ms: null,
    last_status_report_ms: null,
    last_error: null,
  };
}

const eventKey = daemonKey("daemon.events");
const alphaLogKey = projectKey("project.logs", "p1");
const betaLogKey = projectKey("project.logs", "p2");

function activity(params: Record<string, string> = {}) {
  const bus = daemonEventBus();
  bus.snapshot(daemonKey("daemon.live_chats"), {
    schema_version: 1,
    engines: [],
    observations: [],
  });
  bus.snapshot(daemonKey("daemon.workers"), [
    daemonWorker("p1", "alpha"),
    daemonWorker("p2", "beta"),
  ]);
  bus.snapshot(eventKey, [
    daemonEvent(1, "worker_started", "p1", { message: "alpha event" }),
    daemonEvent(2, "worker_started", "p2", { message: "beta event" }),
  ]);
  bus.snapshot(alphaLogKey, {
    lines: ["alpha log"],
    retention_boundary: false,
  });
  bus.snapshot(betaLogKey, { lines: ["beta log"], retention_boundary: false });
  const store = setUpStore({ config: dashboardConfig });
  store.dispatch(navigateDashboard({ page: "activity", params }));
  const view = render(<ActivityPage />, { store });
  bus.start(store);
  return { ...view, bus };
}

describe("ActivityPage snapshots", () => {
  it("preselects project logs and event filter from the route and switches scopes", async () => {
    const { bus, store, user } = activity({ projectId: "p2" });
    expect(await screen.findByText("beta log")).toBeInTheDocument();
    expect(bus.has(betaLogKey)).toBe(true);
    expect(bus.has(alphaLogKey)).toBe(false);
    await user.click(screen.getByRole("tab", { name: "Events" }));
    expect(await screen.findByText("beta event")).toBeInTheDocument();
    expect(screen.queryByText("alpha event")).toBeNull();
    act(() => {
      store.dispatch(
        navigateDashboard({ page: "activity", params: { projectId: "p1" } }),
      );
    });
    expect(await screen.findByText("alpha event")).toBeInTheDocument();
    expect(screen.queryByText("beta event")).toBeNull();
    await user.click(screen.getByRole("tab", { name: "Log tail" }));
    expect(await screen.findByText("alpha log")).toBeInTheDocument();
    expect(bus.has(betaLogKey)).toBe(false);
    expect(bus.opens).toHaveLength(1);
  });

  it("shows the unfiltered snapshot and replaces the entire bounded timeline", async () => {
    const { bus, user } = activity();
    await user.click(screen.getByRole("tab", { name: "Events" }));
    expect(await screen.findByText("alpha event")).toBeInTheDocument();
    expect(screen.getByText("beta event")).toBeInTheDocument();
    bus.snapshot(eventKey, [
      {
        ...daemonEvent(3, "worker_started", "p1", { message: "old retained" }),
        seq: "9007199254740992",
      },
      {
        ...daemonEvent(4, "worker_started", "p2", { message: "new retained" }),
        seq: "9007199254740993",
      },
    ]);
    expect(await screen.findByText("new retained")).toBeInTheDocument();
    expect(screen.queryByText("alpha event")).toBeNull();
    expect(screen.queryByText("beta event")).toBeNull();
    expect(
      screen
        .getByText("new retained")
        .compareDocumentPosition(screen.getByText("old retained")) &
        Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
  });

  it("freezes the display while paused and resumes with the latest bounded log snapshot", async () => {
    const { bus, user } = activity({ projectId: "p1" });
    expect(await screen.findByText("alpha log")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Pause" }));
    bus.snapshot(alphaLogKey, {
      lines: ["retained one", "retained two"],
      retention_boundary: true,
    });
    expect(screen.getByText("alpha log")).toBeInTheDocument();
    expect(screen.queryByText(/retained one/)).toBeNull();
    await user.click(screen.getByRole("button", { name: "Resume" }));
    expect(await screen.findByText(/retained one/)).toBeInTheDocument();
    expect(screen.getByText(/Earlier output not retained/)).toBeInTheDocument();
    expect(screen.queryByText("alpha log")).toBeNull();
    await user.click(screen.getByRole("button", { name: "Clear" }));
    expect(screen.queryByText(/retained one/)).toBeNull();
    bus.snapshot(alphaLogKey, {
      lines: ["retained two", "new log"],
      retention_boundary: false,
    });
    await waitFor(() =>
      expect(screen.getByText("new log")).toBeInTheDocument(),
    );
    expect(screen.queryByText(/retained two/)).toBeNull();
    await user.click(screen.getByRole("button", { name: "Pause" }));
    bus.deny(alphaLogKey);
    expect(
      await screen.findByText("Live log projection unavailable."),
    ).toBeInTheDocument();
    expect(screen.queryByText("new log")).toBeNull();
  });
});
