import { http, HttpResponse } from "msw";
import { describe, expect, it } from "vitest";

import {
  daemonEventBus,
  daemonKey,
} from "../../../__fixtures__/daemonEventBus";
import { setUpStore } from "../../../app/store";
import type { DaemonWorker } from "../../../services/refact/daemon";
import { server } from "../../../utils/mockServer";
import { render, screen, waitFor, within } from "../../../utils/test-utils";
import { ProjectsPage } from "./ProjectsPage";
import { splitProjectWorkers } from "./projectOrdering";

const config = {
  apiKey: "",
  host: "web" as const,
  lspPort: 8488,
  lspUrl: "https://daemon.example.test",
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
    pid: state === "stopped" ? null : 10,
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

const workersKey = daemonKey("daemon.workers");

function renderProjects(workers: DaemonWorker[] | "denied" = []) {
  const bus = daemonEventBus();
  const store = setUpStore({ config });
  if (workers === "denied") bus.deny(workersKey);
  else bus.snapshot(workersKey, workers);
  bus.start(store);
  return { ...render(<ProjectsPage />, { store }), bus };
}

describe("Projects dashboard", () => {
  it("renders workers without querying waking project proxy endpoints", async () => {
    const legacyRequests: string[] = [];
    server.use(
      http.all(
        /^https:\/\/daemon\.example\.test\/(?:daemon\/v1\/workers$|p\/)/,
        ({ request }) => {
          legacyRequests.push(request.url);
          return new HttpResponse(null, { status: 410 });
        },
      ),
    );

    const { bus } = renderProjects([
      worker("ready-project", "ready", { pinned: true }),
      worker("crashed-project", "crashed", { last_error: "worker exited" }),
      worker("stopped-project", "stopped"),
    ]);

    const readyCard = await screen.findByLabelText("ready-project project");
    const crashedCard = screen.getByLabelText("crashed-project project");
    const stoppedCard = screen.getByLabelText("stopped-project project");
    expect(within(readyCard).getByText("Ready")).toBeInTheDocument();
    expect(within(crashedCard).getByText("Crashed")).toBeInTheDocument();
    expect(
      within(crashedCard).getByRole("button", { name: "Restart" }),
    ).toBeInTheDocument();
    expect(within(stoppedCard).getByText("Stopped")).toBeInTheDocument();
    expect(
      within(stoppedCard).getByText("Starts when you open it"),
    ).toBeInTheDocument();
    expect(within(readyCard).getByText("LSP 2")).toBeInTheDocument();
    expect(within(readyCard).getByText("Busy chats 1")).toBeInTheDocument();
    expect(within(readyCard).getByText("Exec 3")).toBeInTheDocument();
    expect(within(readyCard).queryByLabelText(/index status/i)).toBeNull();
    expect(bus.opens).toHaveLength(1);
    expect(bus.has(workersKey)).toBe(true);
    expect(legacyRequests).toEqual([]);
  });

  it("shows the first-project hero for an empty registry", async () => {
    renderProjects();

    expect(
      await screen.findByText("Add your first project"),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Add project" }),
    ).toBeInTheDocument();
  });

  it("does not mistake denied workers for an empty registry", async () => {
    renderProjects("denied");

    expect(
      await screen.findByText("Projects are unavailable"),
    ).toBeInTheDocument();
    expect(
      screen.queryByText("Add your first project"),
    ).not.toBeInTheDocument();
  });

  it("browses, selects, and opens a project", async () => {
    const browsePaths: (string | undefined)[] = [];
    let openedRoot = "";
    server.use(
      http.post(
        "https://daemon.example.test/daemon/v1/fs/browse",
        async ({ request }) => {
          const body = (await request.json()) as { path?: string };
          browsePaths.push(body.path);
          if (body.path === "/home/refact") {
            return HttpResponse.json({
              path: "/home/refact",
              parent: "/home",
              dirs: [],
              can_open: true,
              truncated: false,
            });
          }
          return HttpResponse.json({
            path: "/home",
            parent: "/",
            dirs: [{ name: "refact", has_git: true }],
            can_open: true,
            truncated: false,
          });
        },
      ),
      http.post(
        "https://daemon.example.test/daemon/v1/projects/open",
        async ({ request }) => {
          const body = (await request.json()) as { root: string };
          openedRoot = body.root;
          return HttpResponse.json({
            project_id: "project-1",
            slug: "refact",
            root: body.root,
            pinned: false,
            worker: {
              project_id: "project-1",
              pid: 42,
              http_port: 8001,
              lsp_port: 9001,
              state: "ready",
            },
            cron_pending: null,
          });
        },
      ),
    );
    const view = renderProjects();

    await view.user.click(
      await screen.findByRole("button", { name: "Add project" }),
    );
    const dialog = await screen.findByRole("dialog");
    await view.user.click(
      await within(dialog).findByRole("button", { name: /refact/i }),
    );
    await waitFor(() => {
      expect(within(dialog).getByText("/home/refact")).toBeInTheDocument();
    });
    await view.user.click(
      within(dialog).getByRole("button", { name: "Select this folder" }),
    );
    expect(within(dialog).getByLabelText("Project path")).toHaveValue(
      "/home/refact",
    );
    await view.user.click(
      within(dialog).getByRole("button", { name: "Add project" }),
    );

    expect(await screen.findByLabelText("refact project")).toBeInTheDocument();
    expect(screen.getByText("Starting")).toBeInTheDocument();
    expect(browsePaths).toEqual([undefined, "/home/refact"]);
    expect(openedRoot).toBe("/home/refact");

    view.bus.snapshot(workersKey, [
      worker("project-1", "ready", { slug: "refact", root: openedRoot }),
    ]);
    expect(await screen.findByText("Ready")).toBeInTheDocument();
    expect(screen.queryByText("Starting")).not.toBeInTheDocument();
    expect(view.bus.controls).toHaveLength(1);
  });

  it("renders the pin control as an icon-only button with an accessible label", async () => {
    renderProjects([worker("ready-project", "ready")]);

    const card = await screen.findByLabelText("ready-project project");
    const pinButton = within(card).getByRole("button", {
      name: "Pin ready-project",
    });
    expect(pinButton).toBeInTheDocument();
    expect(pinButton).toHaveTextContent("");
  });
});

describe("Project ordering", () => {
  it("orders pinned → ready → starting → stopped alphabetically and splits missing", () => {
    const { present, missing } = splitProjectWorkers([
      worker("zeta-stopped", "stopped"),
      worker("missing-b", "stopped", { root_exists: false }),
      worker("alpha-ready", "ready"),
      worker("pinned-z", "stopped", { pinned: true }),
      worker("beta-starting", "starting"),
      worker("missing-a", "ready", { root_exists: false }),
      worker("pinned-a", "ready", { pinned: true }),
      worker("alpha-stopped", "stopped"),
    ]);

    expect(present.map((entry) => entry.slug)).toEqual([
      "pinned-a",
      "pinned-z",
      "alpha-ready",
      "beta-starting",
      "alpha-stopped",
      "zeta-stopped",
    ]);
    expect(missing.map((entry) => entry.slug)).toEqual([
      "missing-a",
      "missing-b",
    ]);
  });

  it("treats workers without root_exists as present", () => {
    const { present, missing } = splitProjectWorkers([
      worker("legacy-daemon-row", "ready"),
    ]);

    expect(present).toHaveLength(1);
    expect(missing).toHaveLength(0);
  });
});

describe("Missing projects", () => {
  it("collapses a 49-project fixture to real cards plus a missing group", async () => {
    const realWorkers = Array.from({ length: 8 }, (_, index) =>
      worker(`real-${String(index)}`, index === 0 ? "ready" : "stopped"),
    );
    const missingWorkers = Array.from({ length: 41 }, (_, index) =>
      worker(`unittest-${String(index)}`, "stopped", { root_exists: false }),
    );

    renderProjects([
      ...missingWorkers.slice(0, 20),
      ...realWorkers,
      ...missingWorkers.slice(20),
    ]);

    await screen.findByLabelText("real-0 project");
    expect(screen.getAllByLabelText(/ project$/)).toHaveLength(8);
    const toggle = screen.getByRole("button", {
      name: /Missing projects \(41\)/,
    });
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByText("/work/unittest-0")).not.toBeInTheDocument();
    expect(
      screen.queryByLabelText("unittest-0 project"),
    ).not.toBeInTheDocument();
  });

  it("expands missing projects and bulk-forgets them sequentially after confirmation", async () => {
    const forgotten: string[] = [];
    server.use(
      http.delete(
        "https://daemon.example.test/daemon/v1/projects/:projectId",
        ({ params }) => {
          forgotten.push(String(params.projectId));
          return HttpResponse.json({ ok: true });
        },
      ),
    );

    const view = renderProjects([
      worker("real-project", "stopped"),
      worker("unittest-2", "stopped", { root_exists: false }),
      worker("unittest-0", "stopped", { root_exists: false }),
      worker("unittest-1", "stopped", { root_exists: false }),
    ]);

    const toggle = await screen.findByRole("button", {
      name: /Missing projects \(3\)/,
    });
    await view.user.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByText("/work/unittest-0")).toBeInTheDocument();
    expect(screen.getByText("/work/unittest-1")).toBeInTheDocument();
    expect(screen.getByText("/work/unittest-2")).toBeInTheDocument();

    await view.user.click(
      screen.getByRole("button", { name: "Forget all missing" }),
    );
    const dialog = await screen.findByRole("dialog");
    expect(
      within(dialog).getByText("Forget 3 missing projects?"),
    ).toBeInTheDocument();
    await view.user.click(
      within(dialog).getByRole("button", { name: "Forget 3 projects" }),
    );

    await waitFor(() =>
      expect(forgotten).toEqual(["unittest-0", "unittest-1", "unittest-2"]),
    );
    await waitFor(() =>
      expect(screen.queryByRole("dialog")).not.toBeInTheDocument(),
    );
    view.bus.snapshot(workersKey, [worker("real-project", "stopped")]);
    await waitFor(() => expect(toggle).not.toBeInTheDocument());
    expect(screen.getByLabelText("real-project project")).toBeInTheDocument();
    expect(view.bus.controls).toHaveLength(1);
  });
});
