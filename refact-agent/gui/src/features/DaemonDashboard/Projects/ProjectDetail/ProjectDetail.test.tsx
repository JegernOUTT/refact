import { http, HttpResponse } from "msw";
import { act } from "react-dom/test-utils";
import { describe, expect, it, vi } from "vitest";

import {
  daemonEventBus,
  daemonKey,
  projectKey,
} from "../../../../__fixtures__/daemonEventBus";
import { setUpStore } from "../../../../app/store";
import type { IndexingStatus } from "../../../../services/refact/clientState";
import { workingIndexingStatus } from "../../../../services/refact/clientStateFixture";
import type { DaemonWorker } from "../../../../services/refact/daemon";
import { stopEventBus } from "../../../../services/refact/eventBus/store";
import { encodeVariant } from "../../../../services/refact/eventBus/variant";
import { server } from "../../../../utils/mockServer";
import { render, screen, waitFor, within } from "../../../../utils/test-utils";
import { ProjectsPage } from "../ProjectsPage";
import { ProjectDetailPage } from "./ProjectDetailPage";

const config = {
  apiKey: "",
  host: "web" as const,
  lspPort: 8488,
  lspUrl: "https://daemon.example.test",
  surface: "dashboard" as const,
  themeProps: {},
};

const BASE = "https://daemon.example.test";
const PROJECT = "demo-project";

const workersKey = daemonKey("daemon.workers");
const eventsKey = daemonKey("daemon.events");
const indexingKey = projectKey("workspace.indexing", PROJECT);
const overviewKey = projectKey("codeintel.status", PROJECT, "overview-e30");
const healthKey = projectKey("codeintel.status", PROJECT, "health-e30");
const gitKey = projectKey("workspace.git", PROJECT);
const gitBranchesKey = projectKey(
  "workspace.git",
  PROJECT,
  encodeVariant("branches", { root: `/work/${PROJECT}` }),
);
const chatsKey = projectKey("history.list", PROJECT);
const tasksKey = projectKey("tasks.list", PROJECT);

function worker(
  state: string,
  extra: Partial<DaemonWorker> = {},
): DaemonWorker {
  return {
    project_id: PROJECT,
    slug: PROJECT,
    root: `/work/${PROJECT}`,
    pinned: false,
    last_active_ms: 1,
    state,
    pid: state === "stopped" ? null : 10,
    rss_bytes: state === "ready" ? 209_715_200 : null,
    cpu_percent: state === "ready" ? 12.3 : null,
    uptime_secs: state === "ready" ? 4_000 : null,
    http_port: state === "stopped" ? null : 8001,
    lsp_port: state === "stopped" ? null : 9001,
    lsp_clients: 2,
    busy_chats: 1,
    exec_running: 3,
    live_proxy_streams: 0,
    cron_next_fire_ms: null,
    idle_deadline_ms: null,
    last_status_report_ms: 1,
    last_error: null,
    ...extra,
  };
}

const codeIntelOverview = {
  counts: { nodes: 120, edges: 340, files: 25 },
  index_state: { queued: 0, cross_file_edges: 340, cross_file_ready: true },
  scc_count: 1,
  largest_scc: 4,
  component_count: 2,
  top_pagerank: [],
  top_betweenness: [],
  file_centrality: { top_pagerank: [], top_betweenness: [] },
  community_count: 6,
  dead_code_count: 7,
};

const codeIntelHealth = {
  index_state: { queued: 0, cross_file_edges: 340, cross_file_ready: true },
  aggregate: {
    file_count: 25,
    function_count: 90,
    avg_score: 7.4,
    grade: "B",
    max_complexity: 14,
    avg_maintainability: 61.2,
    avg_duplication_pct: 4.5,
    biomarker_count: 11,
    refactoring_count: 3,
  },
  files: [
    {
      path: "src/messy.ts",
      lang: "ts",
      score: 3.1,
      grade: "D",
      complexity: 14,
      maintainability: 40,
      max_complexity: 14,
      avg_maintainability: 40,
      function_count: 9,
      duplication_pct: 12,
      dry_violation: true,
      defect_score: 4,
      maintainability_score: 3,
      performance_score: 6,
      biomarker_count: 6,
      refactoring_count: 2,
      functions: [],
      findings: [],
      refactorings: [],
    },
  ],
};

const gitStatus = {
  roots: [
    {
      root: `/work/${PROJECT}`,
      branch: "main",
      head_detached: false,
      ahead: 0,
      behind: 0,
      staged: [
        {
          relative_path: "a.ts",
          absolute_path: `/work/${PROJECT}/a.ts`,
          status: "MODIFIED",
        },
      ],
      unstaged: [],
      untracked_included: false,
    },
  ],
};

const gitLog = {
  roots: [
    {
      root: `/work/${PROJECT}`,
      commits: [
        {
          oid: "abcdef1234567890",
          short_oid: "abcdef1",
          time_ms: Date.now() - 60_000,
          author_name: "Ada",
          author_email: "ada@example.test",
          message_first_line: "feat: add detail page",
          message: "feat: add detail page",
        },
      ],
    },
  ],
};

const gitBranches = {
  roots: [
    {
      root: `/work/${PROJECT}`,
      current: "main",
      branches: [
        { name: "main", is_head: true, upstream: null },
        { name: "dev", is_head: false, upstream: null },
      ],
    },
  ],
};

const trajectories = [
  {
    id: "chat-1",
    title: "Fix the parser",
    created_at: "2026-07-18T00:00:00Z",
    updated_at: "2026-07-18T01:00:00Z",
    model: "claude",
    mode: "agent",
    message_count: 12,
  },
  {
    id: "chat-2",
    title: "Improve tests",
    created_at: "2026-07-17T00:00:00Z",
    updated_at: "2026-07-17T01:00:00Z",
    model: "claude",
    mode: "agent",
    message_count: 4,
  },
];

const tasks = [
  {
    id: "task-1",
    name: "Ship detail page",
    status: "active",
    created_at: "2026-07-18T00:00:00Z",
    updated_at: "2026-07-18T01:00:00Z",
    cards_total: 5,
    cards_done: 2,
    cards_failed: 0,
    agents_active: 1,
  },
  {
    id: "task-2",
    name: "Old idea",
    status: "planning",
    created_at: "2026-07-18T00:00:00Z",
    updated_at: "2026-07-18T00:30:00Z",
    cards_total: 0,
    cards_done: 0,
    cards_failed: 0,
    agents_active: 0,
  },
];

function renderDetail({
  initialWorker = worker("ready"),
  initialIndexing = workingIndexingStatus,
  seedHealth = true,
}: {
  initialWorker?: DaemonWorker;
  initialIndexing?: IndexingStatus;
  seedHealth?: boolean;
} = {}) {
  const bus = daemonEventBus();
  const store = setUpStore({ config });
  bus.snapshot(workersKey, [initialWorker]);
  bus.snapshot(indexingKey, {
    schema_version: 1,
    sections: { indexing: initialIndexing },
  });
  bus.snapshot(overviewKey, codeIntelOverview);
  if (seedHealth) bus.snapshot(healthKey, codeIntelHealth);
  bus.snapshot(gitKey, gitStatus);
  bus.snapshot(gitBranchesKey, gitBranches);
  bus.snapshot(chatsKey, {
    trajectories,
    pagination: { next_cursor: null, has_more: false, total_count: 2 },
  });
  bus.snapshot(tasksKey, { type: "snapshot", tasks });
  bus.start(store);
  const view = render(<ProjectDetailPage projectId={PROJECT} />, { store });
  return { bus, store, view };
}

function recordUnexpectedHttp() {
  const requests: string[] = [];
  server.use(
    http.all("*", ({ request }) => {
      requests.push(`${request.method} ${request.url}`);
      return new HttpResponse(null, { status: 410 });
    }),
  );
  return requests;
}

describe("ProjectDetailPage", () => {
  it("gates project subscriptions behind a stopped worker and starts it on demand", async () => {
    const unexpected = recordUnexpectedHttp();
    let restarts = 0;
    server.use(
      http.post(`${BASE}/daemon/v1/projects/${PROJECT}/restart`, () => {
        restarts += 1;
        return HttpResponse.json({
          project_id: PROJECT,
          pid: 42,
          http_port: 8001,
          lsp_port: 9001,
          state: "ready",
        });
      }),
    );

    const { bus, view } = renderDetail({ initialWorker: worker("stopped") });

    expect(await screen.findByText("Worker is stopped")).toBeInTheDocument();
    expect(screen.getAllByText(`/work/${PROJECT}`).length).toBeGreaterThan(0);
    expect(bus.has(workersKey)).toBe(true);
    expect(bus.has(indexingKey)).toBe(false);
    expect(bus.has(overviewKey)).toBe(false);
    expect(restarts).toBe(0);

    await view.user.click(screen.getByRole("button", { name: "Start worker" }));
    await waitFor(() => expect(restarts).toBe(1));
    expect(screen.getByText("Worker is stopped")).toBeInTheDocument();
    expect(bus.has(indexingKey)).toBe(false);
    bus.snapshot(workersKey, [worker("ready")]);

    expect(await screen.findByText("Index brain")).toBeInTheDocument();
    expect(await screen.findByText("Code graph")).toBeInTheDocument();
    expect(await screen.findByText("working")).toBeInTheDocument();
    expect(bus.has(indexingKey)).toBe(true);
    expect(bus.has(overviewKey)).toBe(true);
    expect(bus.opens).toHaveLength(1);
    expect(unexpected).toEqual([]);
  });

  it("surfaces restart failure in the worker gate and keeps retry available", async () => {
    let attempts = 0;
    server.use(
      http.post(`${BASE}/daemon/v1/projects/${PROJECT}/restart`, () => {
        attempts += 1;
        return HttpResponse.json(
          { error: "spawn failed: binary missing" },
          { status: 500 },
        );
      }),
    );

    const { view } = renderDetail({ initialWorker: worker("stopped") });

    expect(await screen.findByText("Worker is stopped")).toBeInTheDocument();
    await view.user.click(screen.getByRole("button", { name: "Start worker" }));

    expect(await screen.findByRole("alert")).toHaveTextContent(
      "spawn failed: binary missing",
    );
    expect(screen.getByRole("button", { name: "Start worker" })).toBeEnabled();

    await view.user.click(screen.getByRole("button", { name: "Start worker" }));
    await waitFor(() => expect(attempts).toBe(2));
  });

  it("renders overview, health, git, chats, tasks, activity, and settings tabs from fixtures", async () => {
    const unexpected = recordUnexpectedHttp();
    const commitHistory: URL[] = [];
    server.use(
      http.get(`${BASE}/p/${PROJECT}/v1/git/log`, ({ request }) => {
        commitHistory.push(new URL(request.url));
        return HttpResponse.json(gitLog);
      }),
    );
    const { bus, view } = renderDetail();
    bus.snapshot(eventsKey, [
      {
        seq: "9007199254740993",
        ts_ms: Date.now(),
        kind: "worker_started",
        project_id: PROJECT,
        payload: {},
      },
      {
        seq: "9007199254740994",
        ts_ms: Date.now(),
        kind: "other_project_event",
        project_id: "someone-else",
        payload: {},
      },
    ]);

    expect(await screen.findByText("Index brain")).toBeInTheDocument();
    expect(screen.getByText("200 MB")).toBeInTheDocument();
    expect(screen.getByText("12.3%")).toBeInTheDocument();

    await view.user.click(screen.getByRole("tab", { name: "Health" }));
    expect(await screen.findByText("B")).toBeInTheDocument();
    expect(screen.getByText("4.5%")).toBeInTheDocument();
    const hotspots = await screen.findByLabelText("Health hotspots");
    expect(within(hotspots).getByText("src/messy.ts")).toBeInTheDocument();
    expect(await screen.findByText("7 candidates")).toBeInTheDocument();

    await view.user.click(screen.getByRole("tab", { name: "Git" }));
    expect(await screen.findByText("main")).toBeInTheDocument();
    const gitRoot = screen.getByLabelText(`Git root /work/${PROJECT}`);
    await waitFor(() =>
      expect(
        within(gitRoot).getByText("Branches").nextElementSibling,
      ).toHaveTextContent("2"),
    );
    expect(commitHistory).toEqual([]);
    await view.user.click(
      screen.getByRole("button", { name: "Load commit history" }),
    );
    expect(
      await screen.findByText("feat: add detail page"),
    ).toBeInTheDocument();
    expect(commitHistory).toHaveLength(1);
    expect(Object.fromEntries(commitHistory[0].searchParams)).toEqual({
      root: `/work/${PROJECT}`,
      limit: "15",
      skip: "0",
    });

    await view.user.click(screen.getByRole("tab", { name: "Activity" }));
    expect(await screen.findByText("worker_started")).toBeInTheDocument();
    expect(screen.queryByText("other_project_event")).not.toBeInTheDocument();

    await view.user.click(screen.getByRole("tab", { name: "Chats" }));
    expect(await screen.findByText("Fix the parser")).toBeInTheDocument();
    const resumeLinks = screen.getAllByRole("link", { name: "Resume" });
    expect(resumeLinks).toHaveLength(2);
    expect(resumeLinks[0]).toHaveAttribute(
      "href",
      `${BASE}/p/${PROJECT}/?chat=chat-1`,
    );
    expect(resumeLinks[1]).toHaveAttribute(
      "href",
      `${BASE}/p/${PROJECT}/?chat=chat-2`,
    );

    await view.user.click(screen.getByRole("tab", { name: "Tasks" }));
    expect(await screen.findByText("Ship detail page")).toBeInTheDocument();
    expect(screen.getByText("2/5 cards · 1 agents")).toBeInTheDocument();
    expect(
      screen.getByRole("link", { name: "Open board" }),
    ).toBeInTheDocument();

    await view.user.click(screen.getByRole("tab", { name: "Settings" }));
    expect(await screen.findByText("Worker controls")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Forget" })).toBeInTheDocument();
    expect(
      screen.getByRole("link", { name: "daemon log tail" }),
    ).toBeInTheDocument();
    expect(unexpected).toEqual([]);
  });

  it("pushes indexing changes and subscribes to other project resources only on demand", async () => {
    const unexpected = recordUnexpectedHttp();
    const { bus, view } = renderDetail({
      initialIndexing: {
        ...workingIndexingStatus,
        counts: null,
        state: "indexing",
        queued: 7,
      },
    });

    expect(await screen.findByText("indexing · 7 queued")).toBeInTheDocument();
    const nodes = screen.getByText("Nodes").nextElementSibling;
    expect(nodes).toHaveTextContent("—");
    bus.delta(indexingKey, {
      schema_version: 1,
      section: "indexing",
      value: {
        ...workingIndexingStatus,
        counts: { nodes: 47, edges: 41, files: 8, fts_docs: 8 },
      },
    });
    expect(await screen.findByText("working")).toBeInTheDocument();
    expect(nodes).toHaveTextContent("47");
    bus.delta(indexingKey, {
      schema_version: 1,
      section: "indexing",
      value: null,
    });
    expect(
      await screen.findByText("Index status is unavailable."),
    ).toBeInTheDocument();
    expect(bus.opens).toHaveLength(1);
    expect(bus.has(overviewKey)).toBe(true);
    for (const key of [healthKey, gitKey, chatsKey, tasksKey]) {
      expect(bus.has(key)).toBe(false);
    }

    await view.user.click(screen.getByRole("tab", { name: "Health" }));
    expect(await screen.findByText("src/messy.ts")).toBeInTheDocument();
    expect(bus.has(healthKey)).toBe(true);
    expect(bus.has(gitKey)).toBe(false);

    await view.user.click(screen.getByRole("tab", { name: "Git" }));
    expect(await screen.findByText("main")).toBeInTheDocument();
    expect(bus.has(gitKey)).toBe(true);
    expect(bus.has(projectKey("workspace.git", "someone-else"))).toBe(false);
    expect(unexpected).toEqual([]);
  });

  it("waits for a late health snapshot and resubscribes to the same key on tab revisit", async () => {
    const { bus, view } = renderDetail({ seedHealth: false });

    await view.user.click(await screen.findByRole("tab", { name: "Health" }));
    await waitFor(() => expect(bus.has(healthKey)).toBe(true));
    expect(
      screen.getByRole("heading", { name: "Code health" }).nextElementSibling,
    ).toHaveTextContent("Loading…");
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();

    await view.user.click(screen.getByRole("tab", { name: "Git" }));
    expect(await screen.findByText("main")).toBeInTheDocument();
    expect(bus.has(healthKey)).toBe(false);
    bus.snapshot(healthKey, {
      ...codeIntelHealth,
      aggregate: { ...codeIntelHealth.aggregate, file_count: 4_053 },
    });
    await view.user.click(screen.getByRole("tab", { name: "Health" }));

    expect(await screen.findByText("4,053")).toBeInTheDocument();
    expect(screen.getByLabelText("Health hotspots")).toBeInTheDocument();
    expect(bus.has(healthKey)).toBe(true);
    expect(bus.opens).toHaveLength(1);
  });

  it("shows unavailable health without an empty result and recovers on the next snapshot", async () => {
    const unexpected = recordUnexpectedHttp();
    const { bus, view } = renderDetail({ seedHealth: false });
    bus.unavailable(healthKey, { code: "unavailable" });

    await view.user.click(await screen.findByRole("tab", { name: "Health" }));
    expect(
      await screen.findByText("Code health could not be loaded."),
    ).toBeInTheDocument();
    expect(screen.queryByLabelText("Health hotspots")).not.toBeInTheDocument();
    expect(bus.has(healthKey)).toBe(true);

    bus.snapshot(healthKey, codeIntelHealth);
    expect(await screen.findByText("src/messy.ts")).toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(unexpected).toEqual([]);
  });

  it("holds one idle bus for five minutes without polling or replacing subscriptions", async () => {
    const unexpected = recordUnexpectedHttp();
    vi.useFakeTimers({
      toFake: [
        "Date",
        "setTimeout",
        "clearTimeout",
        "setInterval",
        "clearInterval",
      ],
    });
    let stop: (() => void) | undefined;
    try {
      const { bus, store, view } = renderDetail();
      stop = () => {
        view.unmount();
        store.dispatch(stopEventBus());
      };
      await vi.waitFor(() => {
        expect(screen.getByText("working")).toBeInTheDocument();
        expect(
          screen.getByText("Dead code candidates").nextElementSibling,
        ).toHaveTextContent("7");
      });
      expect(bus.has(workersKey)).toBe(true);
      expect(bus.has(indexingKey)).toBe(true);
      expect(bus.has(overviewKey)).toBe(true);
      const opened = bus.opens.length;
      const controls = bus.controls.length;
      expect(opened).toBe(1);
      expect(controls).toBeGreaterThan(0);
      const requests = bus.requests.length;
      const start = Date.now();

      for (let heartbeat = 0; heartbeat < 20; heartbeat += 1) {
        await act(async () => {
          await vi.advanceTimersByTimeAsync(15_000);
          bus.heartbeat();
          await vi.advanceTimersByTimeAsync(0);
        });
      }

      expect(Date.now() - start).toBe(300_000);
      expect(store.getState().eventBus.status).toBe("connected");
      expect(bus.opens).toHaveLength(1);
      expect(bus.controls).toHaveLength(controls);
      expect(bus.requests).toHaveLength(requests);
      expect(unexpected).toEqual([]);
      expect(screen.getByText("working")).toBeInTheDocument();
    } finally {
      stop?.();
      vi.useRealTimers();
    }
  });

  it("navigates to the detail route from a project card title", async () => {
    const bus = daemonEventBus();
    const store = setUpStore({ config });
    bus.snapshot(workersKey, [worker("ready")]);
    bus.start(store);
    const view = render(<ProjectsPage />, { store });

    await view.user.click(
      await screen.findByRole("button", {
        name: `Open ${PROJECT} details`,
      }),
    );

    expect(store.getState().daemonDashboard.navigation).toEqual({
      page: "projects",
      params: { projectId: PROJECT },
    });
  });
});
