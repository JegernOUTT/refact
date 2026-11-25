import { http, HttpResponse } from "msw";
import { act } from "react-dom/test-utils";
import { afterEach, describe, expect, it, vi } from "vitest";

import { bugReportApi } from "../../services/refact/bugReport";
import { render, screen, waitFor } from "../../utils/test-utils";
import { server } from "../../utils/mockServer";
import { BugReportPage } from "./BugReportPage";
import { LOG_TAIL_LINES } from "./useBugReportSources";

const context = {
  engine_version: "0.10.14",
  os: "linux x86_64",
  http_port: 8001,
  cache_dir: "/home/user/.cache/refact",
  config_dir: "/home/user/.config/refact",
  workspace_roots: ["/workspace/refact"],
  log_paths: {
    engine_log_target: "/home/user/.cache/refact/daemon/logs/worker-refact.log",
    engine_log_exists: true,
    daemon_log_file: "/home/user/.cache/refact/daemon/logs/daemon.log",
    daemon_log_exists: true,
    daemon_logs_dir: "/home/user/.cache/refact/daemon/logs",
  },
  bundle_default_dir: "/home/user/.cache/refact/bug-reports",
};

const engineLogs = {
  source: "engine",
  path: "/home/user/.cache/refact/daemon/logs/worker-refact.log",
  exists: true,
  lines: [
    "12:00:00 INFO chat/session.rs chat started",
    "12:00:01 ERROR chat/generation.rs Context too large",
  ],
};

const daemonLogs = {
  source: "daemon",
  path: "/home/user/.cache/refact/daemon/logs/daemon.log",
  exists: true,
  lines: ["12:00:00 INFO daemon/supervisor.rs heartbeat ok"],
};

const errors = {
  errors: [
    {
      source: "engine",
      level: "error",
      message: "Context too large and automatic compaction failed",
    },
    {
      source: "daemon",
      level: "error",
      message: "daemon worker crashed unexpectedly",
    },
  ],
};

const PRELOADED_STATE = {
  config: {
    apiKey: "test-token",
    host: "vscode" as const,
    lspPort: 8001,
    lspUrl: "https://engine.example.test/v1/ping",
    themeProps: {},
  },
};

function useBugReportHandlers() {
  server.use(
    http.get("*/v1/bug-report/context", () => HttpResponse.json(context)),
    http.get("*/v1/bug-report/logs", ({ request }) => {
      const url = new URL(request.url);
      return HttpResponse.json(
        url.searchParams.get("source") === "daemon" ? daemonLogs : engineLogs,
      );
    }),
    http.get("*/v1/bug-report/errors", () => HttpResponse.json(errors)),
  );
}

describe("BugReportPage", () => {
  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it("renders log tabs, snapshot lines, aggregated errors and log paths", async () => {
    useBugReportHandlers();
    const onBack = vi.fn();
    const { user } = render(<BugReportPage onBack={onBack} />, {
      preloadedState: PRELOADED_STATE,
    });

    expect(
      await screen.findByText(
        "12:00:01 ERROR chat/generation.rs Context too large",
      ),
    ).toBeInTheDocument();

    expect(
      await screen.findByText(
        "Context too large and automatic compaction failed",
      ),
    ).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Back" }));
    expect(onBack).toHaveBeenCalledTimes(1);
  });

  it("jumps to the source tab when an aggregated error is clicked", async () => {
    useBugReportHandlers();
    const { user } = render(<BugReportPage onBack={vi.fn()} />, {
      preloadedState: PRELOADED_STATE,
    });

    const daemonLine = "12:00:00 INFO daemon/supervisor.rs heartbeat ok";
    expect(screen.queryByText(daemonLine)).not.toBeInTheDocument();

    const errorItem = await screen.findByText(
      "daemon worker crashed unexpectedly",
    );
    await user.click(errorItem);

    expect(await screen.findByText(daemonLine)).toBeInTheDocument();
  });

  it("does not poll diagnostics and refreshes backend and IDE snapshots independently", async () => {
    const reads = { engine: 0, daemon: 0, errors: 0 };
    const latestEngineLine = "12:00:02 INFO freshly appended engine line";
    const latestDaemonLine = "12:00:02 INFO freshly appended daemon line";
    const latestError = "Freshly logged error";
    const postMessage = vi.fn();
    vi.stubGlobal("acquireVsCodeApi", () => ({ postMessage }));
    server.use(
      http.get("*/v1/bug-report/context", () => HttpResponse.json(context)),
      http.get("*/v1/bug-report/logs", ({ request }) => {
        const source =
          new URL(request.url).searchParams.get("source") === "daemon"
            ? "daemon"
            : "engine";
        const initial = source === "engine" ? engineLogs : daemonLogs;
        const latest =
          source === "engine" ? latestEngineLine : latestDaemonLine;
        reads[source] += 1;
        return HttpResponse.json({
          ...initial,
          lines:
            reads[source] === 1 ? initial.lines : [...initial.lines, latest],
        });
      }),
      http.get("*/v1/bug-report/errors", () => {
        reads.errors += 1;
        return HttpResponse.json(
          reads.errors === 1
            ? errors
            : {
                errors: [
                  { source: "engine", level: "error", message: latestError },
                ],
              },
        );
      }),
    );

    vi.useFakeTimers();
    const { store, user } = render(<BugReportPage onBack={vi.fn()} />, {
      preloadedState: PRELOADED_STATE,
    });
    await act(async () => {
      await vi.waitFor(() => {
        const api = bugReportApi.endpoints;
        const state = store.getState();
        expect(api.getBugReportErrors.select(undefined)(state).isSuccess).toBe(
          true,
        );
        for (const source of ["engine", "daemon"] as const) {
          expect(
            api.getBugReportLogs.select({ source, tail: LOG_TAIL_LINES })(state)
              .isSuccess,
          ).toBe(true);
        }
      });
      await vi.advanceTimersByTimeAsync(15_000);
    });
    vi.useRealTimers();

    expect(reads).toEqual({ engine: 1, daemon: 1, errors: 1 });
    expect(postMessage).toHaveBeenCalledExactlyOnceWith({
      type: "ide/requestLogs",
      payload: { limit: LOG_TAIL_LINES },
    });

    const refresh = screen.getByRole("button", {
      name: "Refresh logs and errors",
    });
    await waitFor(() => expect(refresh).toBeEnabled());
    await user.click(refresh);
    expect(await screen.findByText(latestEngineLine)).toBeInTheDocument();
    expect(await screen.findByText(latestError)).toBeInTheDocument();
    await user.click(screen.getByRole("tab", { name: /^Daemon/ }));
    expect(await screen.findByText(latestDaemonLine)).toBeInTheDocument();
    expect(reads).toEqual({ engine: 2, daemon: 2, errors: 2 });
    expect(postMessage).toHaveBeenCalledTimes(1);

    await user.click(screen.getByRole("tab", { name: /^IDE/ }));
    await user.click(screen.getByRole("button", { name: "Refresh IDE logs" }));
    expect(postMessage).toHaveBeenCalledTimes(2);
    expect(postMessage).toHaveBeenLastCalledWith({
      type: "ide/requestLogs",
      payload: { limit: LOG_TAIL_LINES },
    });
    expect(reads).toEqual({ engine: 2, daemon: 2, errors: 2 });
  });
});
