import { act } from "react-dom/test-utils";
import { afterEach, describe, expect, test, vi } from "vitest";
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { Provider } from "react-redux";
import { configureStore } from "@reduxjs/toolkit";
import {
  execEventBus,
  execRow,
  execSnapshot,
} from "../../../__fixtures__/execEventBus";
import {
  eventBusMiddleware,
  eventBusSlice,
  startEventBus,
  stopEventBus,
} from "../../../services/refact/eventBus/store";
import { server } from "../../../utils/mockServer";
import { Theme } from "@radix-ui/themes";

import { ExecToolCard } from "./ExecToolCard";
import { CollapsibleStoreProvider } from "../useStoredOpen";
import type { CollapsibleStore } from "../CollapsibleStore";
import {
  reducer as configReducer,
  updateConfig,
  type Config,
} from "../../../features/Config/configSlice";
import type {
  EventMessage,
  ExecToolMetadata,
  ChatMessage,
  ToolCall,
  ToolEnrichment,
  ToolMessage,
} from "../../../services/refact/types";
import {
  extractExecMetadata,
  isExecToolMetadata,
} from "../../../services/refact/types";
import type { ToolConfirmationPauseReason } from "../../../services/refact/tools";
import { INCIDENTAL_EXTRA_EXEC } from "../../../__fixtures__";
import {
  storedProcessCompleted,
  storedProcessStartResult,
} from "../../../__fixtures__/foldedEvents";

type RenderExecToolOptions = {
  toolName?: React.ComponentProps<typeof ExecToolCard>["toolName"];
  args?: Record<string, unknown>;
  content?: string;
  extra?: ExecToolMetadata;
  toolEnrichment?: ToolEnrichment;
  failed?: boolean;
  host?: Config["host"];
  subchatLog?: string[];
  collapsibleStore?: CollapsibleStore;
  busy?: boolean;
  config?: Partial<Config>;
  pauseReasons?: ToolConfirmationPauseReason[];
  extraMessages?: ChatMessage[];
};

function makeStore(messages: ChatMessage[], options: RenderExecToolOptions) {
  const config: Config = {
    host: options.host ?? "web",
    lspPort: 8001,
    apiKey: null,
    features: {
      statistics: true,
      ast: true,
      images: true,
    },
    themeProps: {
      appearance: "dark",
    },
    shiftEnterToSubmit: false,
    engineServed: true,
    ...options.config,
  };

  return configureStore({
    reducer: {
      config: configReducer,
      eventBus: eventBusSlice.reducer,
      chat: (
        state = {
          current_thread_id: "chat-1",
          threads: {
            "chat-1": {
              thread: {
                messages,
              },
              streaming: options.busy === true,
              waiting_for_response: false,
              confirmation: { pause_reasons: options.pauseReasons ?? [] },
            },
          },
        },
      ) => state,
    },
    middleware: (getDefaultMiddleware) =>
      getDefaultMiddleware().concat(
        eventBusMiddleware as unknown as import("@reduxjs/toolkit").Middleware,
      ),
    preloadedState: {
      config,
    },
  });
}

function renderExecTool(options: RenderExecToolOptions = {}) {
  const id = "tc-exec";
  const toolName = options.toolName ?? "shell";
  const args = options.args ?? { command: "npm test", workdir: "/workspace" };
  const toolCall: ToolCall = {
    id,
    index: 0,
    type: "function",
    function: {
      name: toolName,
      arguments: JSON.stringify(args),
    },
    subchat_log: options.subchatLog,
  };
  const message: ToolMessage | undefined =
    options.content !== undefined ||
    options.extra !== undefined ||
    options.toolEnrichment !== undefined
      ? {
          role: "tool",
          tool_call_id: id,
          content: options.content ?? "",
          tool_failed: options.failed,
          extra:
            options.extra ?? options.toolEnrichment
              ? {
                  ...(options.extra ? { exec: options.extra } : {}),
                  ...(options.toolEnrichment
                    ? { tool_enrichment: options.toolEnrichment }
                    : {}),
                }
              : undefined,
        }
      : undefined;
  const store = makeStore(
    [
      { role: "assistant", content: "", tool_calls: [toolCall] },
      ...(message ? [message] : []),
      ...(options.extraMessages ?? []),
    ],
    options,
  );

  const card = <ExecToolCard toolCall={toolCall} toolName={toolName} />;

  return {
    store,
    ...render(
      <Provider store={store}>
        <Theme>
          {options.collapsibleStore ? (
            <CollapsibleStoreProvider value={options.collapsibleStore}>
              {card}
            </CollapsibleStoreProvider>
          ) : (
            card
          )}
        </Theme>
      </Provider>,
    ),
  };
}

describe("ExecToolCard", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });
  test("shell card renders short description, command, cwd, status, and process id", () => {
    renderExecTool({
      content:
        "hello\n\nThe command was running 0.2s, finished with exit code 0\n",
      extra: {
        process_id: "exec_shell_1",
        status: "exited",
        short_description: "Run tests",
        command: "npm test",
        cwd: "/workspace",
        mode: "foreground",
        exit_code: 0,
        duration_ms: 200,
        transcript: {
          current_bytes: 5,
          next_seq: 1,
          latest_seq: 0,
        },
      },
    });

    expect(screen.getByTestId("exec-tool-card")).toHaveAttribute(
      "data-exec-process-id",
      "exec_shell_1",
    );
    expect(screen.getByTestId("transcript-verb")).toHaveTextContent("Run");
    expect(screen.getByTestId("transcript-target")).toHaveTextContent(
      "Run tests",
    );
    expect(screen.getByTestId("transcript-meta")).toHaveTextContent(/^exit 0$/);
    expect(screen.getByTestId("transcript-timing")).toHaveTextContent("0.2s");
    expect(screen.queryByTestId("exec-status-exited")).toBeNull();
    expect(screen.queryByText("exec_shell_1")).toBeNull();

    fireEvent.click(screen.getByText("Run tests"));

    expect(screen.getByText("exec_shell_1")).toBeInTheDocument();

    expect(screen.getByText("npm test")).toBeInTheDocument();
    expect(screen.getByText("/workspace")).toBeInTheDocument();
    expect(screen.getAllByText("0.2s")).toHaveLength(2);
    expect(screen.getByText("0")).toBeInTheDocument();
  });

  test("renders unified path references and opens a relative IDE file payload", () => {
    const postMessageSpy = vi
      .spyOn(window, "postMessage")
      .mockImplementation(() => undefined);
    vi.stubGlobal("postIntellijMessage", (message: Record<string, unknown>) =>
      window.postMessage(message, "*"),
    );
    try {
      renderExecTool({
        host: "jetbrains",
        extra: {
          process_id: "exec_paths_1",
          status: "exited",
          short_description: "Run path diagnostics",
        },
        toolEnrichment: {
          schema_version: 1,
          references: [
            {
              kind: "path",
              target: "src/main.rs",
              provenance: "heuristic",
              line1: 7,
              line2: 7,
              source: "diagnostic",
              confidence: 0.9,
            },
          ],
        },
      });

      fireEvent.click(screen.getByText("Run path diagnostics"));
      fireEvent.click(screen.getByRole("button", { name: "src/main.rs:7" }));

      expect(postMessageSpy).toHaveBeenCalledWith(
        {
          type: "ide/openFile",
          payload: { file_path: "src/main.rs", line: 7 },
        },
        "*",
      );
    } finally {
      postMessageSpy.mockRestore();
    }
  });

  test("hides path references from a restricted unified envelope", () => {
    renderExecTool({
      extra: {
        process_id: "exec_paths_restricted",
        status: "exited",
        short_description: "Run restricted diagnostics",
      },
      toolEnrichment: {
        schema_version: 1,
        references: [
          {
            kind: "path",
            target: "src/main.rs",
            provenance: "heuristic",
          },
        ],
        privacy: { redacted: true, restricted: true },
      },
    });

    fireEvent.click(screen.getByText("Run restricted diagnostics"));
    expect(
      screen.queryByTestId("exec-path-references"),
    ).not.toBeInTheDocument();
  });

  test("collapses with delayed unmount and persists reopened state by tool-call id", () => {
    vi.useFakeTimers();
    const storedOpen = new Map<string, boolean>([["tc:tc-exec", true]]);
    const advanceTimersByTime: (ms: number) => void =
      vi.advanceTimersByTime.bind(vi);
    const collapsibleStore: CollapsibleStore = {
      get: (key) => storedOpen.get(key),
      set: (key, open) => storedOpen.set(key, open),
    };

    try {
      renderExecTool({
        content: "stdout:\npersisted output\nstderr:\n<empty>\n",
        extra: {
          process_id: "exec_persisted_open",
          status: "exited",
          short_description: "Persisted card",
          command: "npm test",
        },
        collapsibleStore,
      });

      expect(screen.getByTestId("exec-output-view")).toBeInTheDocument();

      fireEvent.click(screen.getByText("Persisted card"));
      expect(storedOpen.get("tc:tc-exec")).toBe(false);
      expect(screen.getByTestId("exec-output-view")).toBeInTheDocument();

      act(() => {
        advanceTimersByTime(199);
      });
      expect(screen.getByTestId("exec-output-view")).toBeInTheDocument();

      act(() => {
        advanceTimersByTime(1);
      });
      expect(screen.queryByTestId("exec-output-view")).not.toBeInTheDocument();

      fireEvent.click(screen.getByText("Persisted card"));
      expect(storedOpen.get("tc:tc-exec")).toBe(true);
      expect(screen.getByTestId("exec-output-view")).toBeInTheDocument();
    } finally {
      vi.useRealTimers();
    }
  });

  test("process_start running background card uses runtime metadata", () => {
    renderExecTool({
      toolName: "process_start",
      args: { command: "npm run dev", mode: "background" },
      content: "Process started\nstdout:\nserver ready\nstderr:\n<empty>\n",
      extra: {
        process_id: "exec_bg_1",
        status: "running",
        short_description: "Start dev server",
        command: "npm run dev",
        cwd: "/workspace/app",
        mode: "background",
        started_at_ms: Date.now() - 4000,
        transcript: {
          current_bytes: 12,
          next_seq: 3,
          latest_seq: 2,
        },
      },
    });

    expect(screen.getByTestId("exec-tool-process_start")).toBeInTheDocument();
    expect(screen.getByText("Start dev server")).toBeInTheDocument();
    expect(
      screen.getByTestId("exec-status-running_in_background"),
    ).toHaveTextContent("Background");

    fireEvent.click(screen.getByText("Start dev server"));

    expect(screen.getByText("exec_bg_1")).toBeInTheDocument();

    expect(screen.getByText("server ready")).toBeInTheDocument();
  });

  test("persisted_output_path offers retained transcript and copy path, never a cache URL", () => {
    const copy = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal("navigator", { clipboard: { writeText: copy } });
    renderExecTool({
      content: "output",
      extra: {
        process_id: "exec_log_1",
        status: "exited",
        short_description: "Read log",
        command: "cat big.log",
        persisted_output_path: "/tmp/refact/exec/exec_log_1.log",
      },
    });

    fireEvent.click(screen.getByText("Read log"));

    expect(screen.queryByRole("button", { name: /open log/i })).toBeNull();
    expect(
      screen.getByRole("button", { name: "Read process transcript" }),
    ).toBeEnabled();
    fireEvent.click(screen.getByRole("button", { name: "Copy log path" }));
    expect(copy).toHaveBeenCalledWith("/tmp/refact/exec/exec_log_1.log");
    expect(
      screen.getByRole("button", { name: "Copy log path" }),
    ).toHaveAttribute(
      "title",
      expect.stringMatching(/Full disk log unavailable here/u) as unknown,
    );
  });

  test("a web transcript opens a scoped authenticated subscription, appends live output and unsubscribes when hidden", async () => {
    const copy = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal("navigator", { clipboard: { writeText: copy } });
    const openSpy = vi.spyOn(window, "open").mockReturnValue(null);
    const process = execRow("exec-log-web", { status: "exited" });
    const bus = execEventBus(() => ({
      type: "snapshot",
      payload: execSnapshot(process, "transcript", {
        start: 3,
        next: 4,
        truncated: true,
        chunks: [{ seq: 3, stream: "stdout", text: "retained log output\n" }],
      }),
    }));
    const network = vi.fn();
    const listener = ({ request }: { request: Request }) => {
      network(request.url);
    };
    server.events.on("request:start", listener);
    server.use(...bus.handlers);
    const { store } = renderExecTool({
      config: {
        engineServed: false,
        lspUrl: "https://engine.example/api",
        apiKey: "log-token",
      },
      content: "output",
      extra: {
        process_id: process.process_id,
        status: "exited",
        short_description: "Read web log",
        persisted_output_path: "/tmp/refact/private.log",
      },
    });
    store.dispatch(startEventBus());
    try {
      await waitFor(() =>
        expect(bus.opens).toEqual([
          {
            url: "https://engine.example/api/v1/event-bus",
            authorization: "Bearer log-token",
          },
        ]),
      );
      fireEvent.click(screen.getByText("Read web log"));
      expect(bus.keys()).toHaveLength(0);
      fireEvent.click(
        screen.getByRole("button", { name: "Read process transcript" }),
      );
      expect(
        await screen.findByText("retained log output"),
      ).toBeInTheDocument();
      const [key] = bus.keys();
      expect(key).toEqual({
        topic: "exec.process",
        scope: {
          kind: "project",
          project_id: "project-fixture",
          chat_id: "chat-1",
          resource_id: process.process_id,
          variant: "transcript",
        },
      });
      bus.publish(key, {
        type: "delta",
        payload: {
          type: "output",
          chunks: [{ seq: 4, stream: "stderr", text: "live output\n" }],
          next: 5,
        },
      });
      expect(
        await screen.findByText(/retained log output live output/),
      ).toBeVisible();
      bus.publish(key, {
        type: "unavailable",
        payload: { code: "unavailable" },
      });
      expect(await screen.findByRole("alert")).toHaveTextContent(
        "Process output unavailable",
      );
      expect(screen.queryByText(/retained log output live output/)).toBeNull();
      bus.publish(key, {
        type: "snapshot",
        payload: execSnapshot(process, "transcript", {
          start: 3,
          next: 5,
          truncated: true,
          chunks: [
            { seq: 3, stream: "stdout", text: "retained log output\n" },
            { seq: 4, stream: "stderr", text: "live output\n" },
          ],
        }),
      });
      expect(
        await screen.findByText(/retained log output live output/),
      ).toBeVisible();
      expect(screen.getByText(/Not the full disk log/u)).toBeInTheDocument();
      expect(openSpy).not.toHaveBeenCalled();
      fireEvent.click(screen.getByRole("button", { name: "Copy transcript" }));
      expect(copy).toHaveBeenCalledWith("retained log output\nlive output\n");
      fireEvent.click(
        screen.getByRole("button", { name: "Hide process transcript" }),
      );
      await waitFor(() => expect(bus.keys()).toEqual([]));
      expect(screen.queryByText(/retained log output/)).toBeNull();
      fireEvent.click(
        screen.getByRole("button", { name: "Read process transcript" }),
      );
      await waitFor(() => expect(bus.keys()).toHaveLength(1));
      fireEvent.click(screen.getByText("Read web log"));
      await waitFor(() => expect(bus.keys()).toEqual([]));
      expect(
        network.mock.calls.every(([url]) =>
          String(url).includes("/v1/event-bus"),
        ),
      ).toBe(true);
    } finally {
      store.dispatch(stopEventBus());
      server.events.removeListener("request:start", listener);
    }
  });

  test("process-topic errors are visible and open transcript content cannot cross engine endpoints", async () => {
    const bus = execEventBus();
    server.use(...bus.handlers);
    const { store } = renderExecTool({
      content: "recorded output",
      extra: {
        process_id: "owned-process",
        status: "exited",
        short_description: "Scoped log",
      },
    });
    store.dispatch(startEventBus());
    try {
      fireEvent.click(screen.getByText("Scoped log"));
      fireEvent.click(
        screen.getByRole("button", { name: "Read process transcript" }),
      );
      await waitFor(() => expect(bus.keys()).toHaveLength(1));
      const [key] = bus.keys();
      bus.fail(key, "unauthorized");
      expect(await screen.findByRole("alert")).toHaveTextContent(
        "Process output unavailable (unauthorized)",
      );
      act(() => {
        store.dispatch(
          updateConfig({
            engineServed: false,
            lspUrl: "https://other-engine.example",
          }),
        );
      });
      expect(screen.queryByRole("alert")).toBeNull();
      expect(screen.getByText("recorded output")).toBeInTheDocument();
      expect(
        screen.getByRole("button", { name: "Read process transcript" }),
      ).toHaveAttribute("aria-expanded", "false");
      await waitFor(() => expect(bus.opens).toHaveLength(2));
      expect(bus.keys()).toEqual([]);
    } finally {
      store.dispatch(stopEventBus());
    }
  });

  test("Open log uses only a supported native bridge and never a web fallback", () => {
    const nativePost = vi.fn();
    vi.stubGlobal("postIntellijMessage", nativePost);
    const fallback = vi
      .spyOn(window, "postMessage")
      .mockImplementation(() => undefined);
    renderExecTool({
      host: "jetbrains",
      content: "output",
      extra: {
        process_id: "exec_log_ide",
        status: "exited",
        short_description: "Read IDE log",
        persisted_output_path: "/tmp/refact/exec/exec_log_ide.log",
      },
    });
    fireEvent.click(screen.getByText("Read IDE log"));
    fireEvent.click(screen.getByRole("button", { name: "Open log in IDE" }));
    expect(nativePost).toHaveBeenCalledWith({
      type: "ide/openFile",
      payload: { file_path: "/tmp/refact/exec/exec_log_ide.log" },
    });
    expect(fallback).not.toHaveBeenCalled();
    nativePost.mockImplementation(() => {
      throw new Error("IDE bridge unavailable");
    });
    fireEvent.click(screen.getByRole("button", { name: "Open log in IDE" }));
    expect(screen.getByRole("alert")).toHaveTextContent(
      "IDE bridge unavailable",
    );
    cleanup();
    vi.unstubAllGlobals();
    renderExecTool({
      host: "jetbrains",
      content: "output",
      extra: {
        process_id: "unsupported",
        status: "exited",
        short_description: "Unsupported IDE",
        persisted_output_path: "/tmp/unsupported.log",
      },
    });
    fireEvent.click(screen.getByText("Unsupported IDE"));
    expect(
      screen.queryByRole("button", { name: "Open log in IDE" }),
    ).toBeNull();
    expect(
      screen.getByRole("button", { name: "Copy log path" }),
    ).toHaveAttribute(
      "title",
      expect.stringMatching(/requires a supported IDE bridge/u) as unknown,
    );
    expect(fallback).not.toHaveBeenCalled();
  });

  test("process_write_stdin result shows bytes_written and chunks_returned", () => {
    renderExecTool({
      toolName: "process_write_stdin",
      args: { process_id: "exec_pty_1", chars: "echo hi\n" },
      content: "Process stdin written",
      extra: {
        process_id: "exec_pty_1",
        status: "running",
        short_description: "Interactive shell",
        command: "bash",
        mode: "background",
        bytes_written: 8,
        chunks_returned: 2,
      },
    });

    expect(screen.getByTestId("transcript-meta")).toHaveTextContent(
      "Wrote 8 bytes, got 2 new chunks",
    );
  });

  test("process_read output renders stdout stderr and cursor metadata", () => {
    renderExecTool({
      toolName: "process_read",
      args: { process_id: "exec_read_1", stream: "all" },
      content: [
        "Process output",
        "process_id: exec_read_1",
        "stdout:",
        "hello out",
        "stderr:",
        "warn err",
        "transcript: next_seq=5, latest_seq=4, current_bytes=18, dropped_bytes=0, truncated_chunks=0, is_truncated=false",
      ].join("\n"),
      extra: {
        process_id: "exec_read_1",
        status: "running",
        short_description: "Read dev server",
        command: "npm run dev",
        mode: "background",
        transcript: {
          since_seq: 2,
          next_seq: 5,
          latest_seq: 4,
          current_bytes: 18,
          is_truncated: false,
        },
      },
    });

    fireEvent.click(screen.getByText("Read dev server"));

    expect(
      screen.getByText(/Cursor: since 2 · next 5 · latest 4/u),
    ).toBeInTheDocument();
    expect(screen.getByText("stdout")).toBeInTheDocument();
    expect(screen.getByText("stderr")).toBeInTheDocument();
    expect(screen.getByText("hello out")).toBeInTheDocument();
    expect(screen.getByText("warn err")).toBeInTheDocument();
  });

  test.each([
    ["failed", "Failed"],
    ["killed", "Killed"],
    ["timed_out", "Timed out"],
  ] as const)("renders %s status distinctly", (status, label) => {
    renderExecTool({
      content: "output",
      extra: {
        process_id: `exec_${status}`,
        status,
        short_description: `Status ${status}`,
        command: "cmd",
      },
      failed: true,
    });

    expect(screen.getByTestId(`exec-status-${status}`)).toHaveTextContent(
      label,
    );
  });

  test("large output is capped and rendered as plain pre text", () => {
    const largeOutput = `stdout:\n${"x".repeat(40_000)}\nstderr:\n<empty>\n`;
    renderExecTool({
      content: largeOutput,
      extra: {
        process_id: "exec_large",
        status: "exited",
        short_description: "Large output",
        command: "cat huge.log",
        transcript: {
          current_bytes: 40_000,
          next_seq: 2,
          latest_seq: 1,
          is_truncated: false,
        },
      },
    });

    fireEvent.click(screen.getByText("Large output"));

    expect(screen.getByTestId("exec-output-view")).toBeInTheDocument();
    expect(screen.getByText(/output capped in UI/u)).toBeInTheDocument();
    expect(screen.getByTestId("exec-truncation-notice")).toBeInTheDocument();
    expect(
      screen.getByTestId("exec-output-view").querySelector("h1, h2, h3, h4"),
    ).toBeNull();
  });

  test("process_list metadata routes with an empty process array", () => {
    renderExecTool({
      toolName: "process_list",
      args: { status: "all" },
      content: "Processes (status: all, scope: all)\ncount: 0\n",
      extra: {
        count: 0,
        status_filter: "all",
        scope_filter: "all",
        processes: [],
      },
    });

    expect(screen.getByTestId("exec-tool-process_list")).toBeInTheDocument();
    expect(screen.getByTestId("transcript-verb")).toHaveTextContent(
      "Processes",
    );
    expect(screen.getByTestId("transcript-target")).toHaveTextContent(
      "all · all",
    );
    expect(screen.getByTestId("transcript-meta")).toHaveTextContent(
      "0 processes",
    );
    expect(
      screen.queryByText(/structured process metadata was not available/u),
    ).not.toBeInTheDocument();
  });

  test("plain text exec result without metadata degrades gracefully", () => {
    renderExecTool({ content: "legacy plain output" });

    expect(screen.getByTestId("transcript-target")).toHaveTextContent(
      "npm test",
    );
    fireEvent.click(screen.getByText("npm test"));
    expect(screen.getByText("legacy plain output")).toBeInTheDocument();
    expect(
      screen.getByText(/structured process metadata was not available/u),
    ).toBeInTheDocument();
  });

  test("output is visible after expanding exec cards", () => {
    renderExecTool({
      content: "stdout:\nall tests passed\nstderr:\n<empty>\n",
      extra: {
        process_id: "exec_success_visible",
        status: "exited",
        short_description: "Run tests",
        command: "npm test",
        exit_code: 0,
      },
    });

    expect(screen.queryByTestId("exec-output-view")).not.toBeInTheDocument();

    fireEvent.click(screen.getByText("Run tests"));
    expect(screen.getByTestId("exec-output-view")).toBeInTheDocument();
    expect(screen.getByText("all tests passed")).toBeInTheDocument();
  });
  test("recorded process state without output is not presented as live activity", () => {
    renderExecTool({
      toolName: "process_start",
      args: { command: "npm run dev", mode: "background" },
      content: "Process started",
      extra: {
        process_id: "exec_waiting_preview",
        status: "running",
        short_description: "Start dev server",
        command: "npm run dev",
        mode: "background",
        transcript: {
          next_seq: 0,
          latest_seq: 0,
          chunks: [],
        },
      },
    });

    expect(screen.queryByTestId("exec-live-preview")).toBeNull();
    expect(document.querySelector(".rf-text-shimmer")).toBeNull();
    expect(screen.queryByText("Recorded")).toBeNull();
    expect(screen.getByText("Start dev server")).toBeInTheDocument();
    expect(screen.queryByTestId("transcript-meta")).toBeNull();
    expect(
      screen.getByTestId("exec-status-running_in_background"),
    ).toHaveTextContent("Background");
  });

  test("running process shows latest output chunk preview", () => {
    renderExecTool({
      toolName: "process_start",
      args: { command: "npm run dev", mode: "background" },
      content: "Process started",
      extra: {
        process_id: "exec_live_preview",
        status: "running",
        short_description: "Start dev server",
        command: "npm run dev",
        mode: "background",
        transcript: {
          next_seq: 2,
          latest_seq: 1,
          chunks: [
            {
              process_id: "exec_live_preview",
              seq: 0,
              stream: "stdout",
              text: "booting\n",
              timestamp_ms: 1,
            },
            {
              process_id: "exec_live_preview",
              seq: 1,
              stream: "stderr",
              text: "server ready\n",
              timestamp_ms: 2,
            },
          ],
        },
      },
    });

    expect(screen.getByTestId("transcript-meta")).toHaveTextContent(
      "server ready",
    );
  });

  test("running process shows subchat progress preview", () => {
    renderExecTool({
      toolName: "shell",
      args: { command: "npm test" },
      busy: true,
      subchatLog: ["stdout:\ncompiling\nstderr:\nwarning: noisy gremlin"],
    });

    expect(screen.getByTestId("transcript-meta")).toHaveTextContent(
      "running · warning: noisy gremlin",
    );
  });

  test("failed process stays collapsed until opened", () => {
    renderExecTool({
      content: "stdout:\n<empty>\nstderr:\nboom\n",
      failed: true,
      extra: {
        process_id: "exec_failed_open",
        status: "failed",
        short_description: "Run failing command",
        command: "npm test",
      },
    });

    expect(
      screen.queryByRole("button", { name: /show output/i }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: /hide output/i }),
    ).not.toBeInTheDocument();
    expect(screen.queryByTestId("exec-output-view")).not.toBeInTheDocument();

    fireEvent.click(screen.getByText("Run failing command"));
    expect(screen.getByTestId("exec-output-view")).toBeInTheDocument();
    expect(screen.getByText("boom")).toBeInTheDocument();
    expect(screen.getByTestId("exec-output-view")).toBeInTheDocument();
    expect(screen.getByText("boom")).toBeInTheDocument();
  });
});
function processCompletedEvent(
  processId: string,
  payload: Record<string, unknown> = {},
): EventMessage {
  const eventPayload = {
    process_id: processId,
    status: "exited",
    exit_code: 0,
    duration_ms: 12_000,
    short_description: "Start dev server",
    mode: "background",
    ...payload,
  };
  return {
    role: "event",
    content: `Background process '${processId}' exited (exit 0)`,
    message_id: `event-${processId}`,
    subkind: "process_completed",
    source: "exec.registry",
    payload: eventPayload,
    extra: {
      event: {
        subkind: "process_completed",
        source: "exec.registry",
        payload: eventPayload,
      },
    },
  };
}

const RUNNING_START: ExecToolMetadata = {
  process_id: "exec_folded",
  status: "running",
  short_description: "Start dev server",
  command: "npm run dev",
  mode: "background",
};

describe("ExecToolCard folded completion and missing results", () => {
  afterEach(cleanup);

  test("a folded process_completed event shows the final outcome on the start row", () => {
    renderExecTool({
      toolName: "process_start",
      args: { command: "npm run dev", mode: "background" },
      content: "Process started",
      extra: RUNNING_START,
      extraMessages: [processCompletedEvent("exec_folded")],
    });

    expect(screen.getByTestId("exec-tool-card")).toHaveAttribute(
      "data-exec-status",
      "exited",
    );
    expect(screen.queryByTestId("transcript-status-pill")).toBeNull();
    expect(screen.getByTestId("transcript-meta")).toHaveTextContent(/^exit 0$/);
    expect(screen.getByTestId("transcript-timing")).toHaveTextContent("12.0s");
    expect(screen.queryByRole("button", { name: "Stop" })).toBeNull();

    fireEvent.click(screen.getByText("Start dev server"));
    expect(screen.getByText("Exit")).toBeInTheDocument();
    expect(screen.getByText("Duration")).toBeInTheDocument();
  });

  test("a folded failure maps through the process status vocabulary", () => {
    renderExecTool({
      toolName: "process_start",
      args: { command: "npm run dev", mode: "background" },
      content: "Process started",
      extra: RUNNING_START,
      extraMessages: [
        processCompletedEvent("exec_folded", {
          status: "failed",
          exit_code: 2,
        }),
      ],
    });

    expect(screen.getByTestId("transcript-status-pill")).toHaveTextContent(
      "Failed",
    );
    expect(screen.getByTestId("transcript-meta")).toHaveTextContent("exit 2");
  });

  test("a folded non-zero exit reads as failed, like the event row it replaces", () => {
    renderExecTool({
      toolName: "process_start",
      args: { command: "npm test", mode: "background" },
      content: "Process started",
      extra: RUNNING_START,
      extraMessages: [
        processCompletedEvent("exec_folded", {
          status: "exited",
          exit_code: 1,
        }),
      ],
    });

    expect(screen.getByTestId("exec-tool-card")).toHaveAttribute(
      "data-status",
      "failed",
    );
    expect(screen.getByTestId("transcript-meta")).toHaveTextContent("exit 1");
  });

  test("a completion event for another process does not change the row", () => {
    renderExecTool({
      toolName: "process_start",
      args: { command: "npm run dev", mode: "background" },
      content: "Process started",
      extra: RUNNING_START,
      extraMessages: [processCompletedEvent("exec_other")],
    });

    expect(
      screen.getByTestId("exec-status-running_in_background"),
    ).toBeInTheDocument();
  });

  test("reads never absorb the completion event", () => {
    renderExecTool({
      toolName: "process_read",
      args: { process_id: "exec_folded" },
      content: "stdout:\nready\n",
      extra: { ...RUNNING_START, status: "running" },
      extraMessages: [processCompletedEvent("exec_folded")],
    });

    expect(screen.getByTestId("exec-tool-card")).toHaveAttribute(
      "data-exec-status",
      "running_in_background",
    );
  });

  test("an idle thread without a recorded result shows No result", () => {
    renderExecTool({ toolName: "shell" });

    const pill = screen.getByTestId("transcript-status-pill");
    expect(pill).toHaveTextContent("No result");
    expect(pill).not.toHaveTextContent("Unknown");
    expect(screen.queryByTestId("transcript-meta")).toBeNull();
  });

  test("a busy thread without a result shows the call as running", () => {
    const { container } = renderExecTool({ toolName: "shell", busy: true });

    expect(
      container.querySelector('[data-testid="exec-tool-card"]'),
    ).toHaveAttribute("data-status", "running");
    expect(screen.queryByText("No result")).toBeNull();
  });

  test("an older unresolved call shows No result while a newer turn streams", () => {
    renderExecTool({
      toolName: "shell",
      busy: true,
      extraMessages: [
        { role: "user", content: "next step" },
        {
          role: "assistant",
          content: "",
          tool_calls: [
            {
              id: "tc-newer",
              index: 0,
              type: "function",
              function: { name: "shell", arguments: "{}" },
            },
          ],
        },
      ],
    });

    expect(screen.getByTestId("transcript-status-pill")).toHaveTextContent(
      "No result",
    );
  });

  test("a call paused for confirmation shows Needs approval", () => {
    renderExecTool({
      toolName: "shell",
      pauseReasons: [
        {
          type: "confirmation",
          tool_name: "shell",
          command: "npm test",
          rule: "*",
          tool_call_id: "tc-exec",
          integr_config_path: null,
        },
      ],
    });

    expect(screen.getByTestId("transcript-status-pill")).toHaveTextContent(
      "Needs approval",
    );
  });
});

describe("ExecToolCard historical rows without extra.exec", () => {
  afterEach(cleanup);

  test("a stored process_start result shows facts from its content header", () => {
    const stored = storedProcessStartResult("tc-exec", "exec_7e7788ba");
    renderExecTool({
      toolName: "process_start",
      args: { command: "npm run dev" },
      content: stored.content as string,
      failed: true,
    });

    const card = screen.getByTestId("exec-tool-card");
    expect(card).toHaveAttribute("data-exec-process-id", "exec_7e7788ba");
    expect(card).toHaveAttribute("data-exec-status", "failed");
    expect(screen.getByTestId("transcript-target")).toHaveTextContent(
      "Start local GUI preview for the Buddy page audit",
    );
    expect(
      screen.queryByText(/structured process metadata was not available/u),
    ).toBeNull();

    fireEvent.click(screen.getByTestId("transcript-target"));
    expect(screen.getByText("exec_7e7788ba")).toBeInTheDocument();
    expect(screen.getByText("Mode")).toBeInTheDocument();
    expect(screen.getByText("background")).toBeInTheDocument();
    expect(screen.getByText("/workspace/refact-agent/gui")).toBeInTheDocument();
  });

  test("a stored completion event folds into the header-only start row", () => {
    const stored = storedProcessStartResult("tc-exec", "exec_7e7788ba");
    renderExecTool({
      toolName: "process_start",
      args: { command: "npm run dev" },
      content: stored.content as string,
      failed: true,
      extraMessages: [storedProcessCompleted("exec_7e7788ba")],
    });

    expect(screen.getByTestId("exec-tool-card")).toHaveAttribute(
      "data-exec-status",
      "failed",
    );
    expect(screen.getByTestId("transcript-timing")).toHaveTextContent("1.3s");
  });
});

describe("isExecToolMetadata", () => {
  test("isExecToolMetadata_accepts_single_process_shape", () => {
    expect(
      isExecToolMetadata({ process_id: "exec_shell_1", status: "running" }),
    ).toBe(true);
  });

  test("isExecToolMetadata_accepts_process_list_shape", () => {
    expect(isExecToolMetadata({ processes: [] })).toBe(true);
  });

  test("isExecToolMetadata_rejects_incidental_command_only", () => {
    expect(isExecToolMetadata(INCIDENTAL_EXTRA_EXEC.exec)).toBe(false);
    expect(extractExecMetadata(INCIDENTAL_EXTRA_EXEC)).toBeUndefined();
  });

  test("isExecToolMetadata_rejects_status_only_without_process_id", () => {
    expect(isExecToolMetadata({ status: "running" })).toBe(false);
  });

  test("isExecToolMetadata_rejects_empty_object", () => {
    expect(isExecToolMetadata({})).toBe(false);
  });
});

describe("ExecToolCard snapshot rows and strict start parsing", () => {
  afterEach(cleanup);

  test.each(["process_read", "process_wait"] as const)(
    "%s of a running background process is a quiet snapshot with the state in meta",
    (toolName) => {
      renderExecTool({
        toolName,
        args: { process_id: "exec_folded" },
        content: "Process output\nprocess_id: exec_folded\n",
        extra: { ...RUNNING_START, duration_ms: 12_000 },
      });

      const card = screen.getByTestId("exec-tool-card");
      expect(card).toHaveAttribute("data-transcript-status", "done");
      expect(screen.queryByTestId("transcript-status-pill")).toBeNull();
      expect(screen.getByTestId("transcript-meta")).toHaveTextContent(
        "running in background · 12s",
      );
      expect(screen.queryByRole("button", { name: "Stop" })).toBeNull();
    },
  );

  test("a historical header-only process_read snapshot never shows a live pill", () => {
    renderExecTool({
      toolName: "process_read",
      args: { process_id: "exec_hist" },
      content: [
        "Process output",
        "process_id: exec_hist",
        "short_description: dev server",
        "status: running",
        "mode: background",
        "",
        "since_seq: 0",
      ].join("\n"),
    });

    expect(screen.getByTestId("exec-tool-card")).toHaveAttribute(
      "data-transcript-status",
      "done",
    );
    expect(screen.getByTestId("transcript-meta")).toHaveTextContent(
      "running in background",
    );
    expect(screen.queryByRole("button", { name: "Stop" })).toBeNull();
  });

  test("a reported killed or failed state stays an alert on a read row", () => {
    renderExecTool({
      toolName: "process_read",
      args: { process_id: "exec_folded" },
      content: "Process output",
      extra: { ...RUNNING_START, status: "failed" },
    });
    expect(screen.getByTestId("exec-tool-card")).toHaveAttribute(
      "data-transcript-status",
      "failed",
    );
  });

  test("a failed read call is failed and a missing read follows the shared no-result rule", () => {
    renderExecTool({
      toolName: "process_read",
      args: { process_id: "exec_folded" },
      content: "process not found",
      failed: true,
    });
    expect(screen.getByTestId("exec-tool-card")).toHaveAttribute(
      "data-transcript-status",
      "failed",
    );
    cleanup();
    renderExecTool({
      toolName: "process_wait",
      args: { process_id: "exec_folded" },
    });
    expect(screen.getByTestId("transcript-status-pill")).toHaveTextContent(
      "No result",
    );
  });

  test("a background start without a recorded completion keeps its Background status", () => {
    renderExecTool({
      toolName: "process_start",
      args: { command: "npm run dev" },
      content: "Process started",
      extra: RUNNING_START,
    });
    expect(screen.getByTestId("exec-tool-card")).toHaveAttribute(
      "data-transcript-status",
      "waiting",
    );
  });

  test("a header-only background shell start with warning prefixes is a start row", () => {
    renderExecTool({
      toolName: "shell",
      args: { command: "npm run watch", run_in_background: true },
      content: [
        "⚠️ Worktree scope: shell cwd/workdir is enforced as '/wt'; OS confinement follows the terminal security mode",
        "⚠️ Sandbox preferred but full enforcement is unavailable (bwrap: partial); command ran unconfined.",
        "Process started in background",
        "process_id: exec_bg_hdr",
        "short_description: Watch files",
        "status: running",
        "mode: background",
        "Use process_read or wait with a process target to retrieve output later.",
      ].join("\n"),
    });

    const card = screen.getByTestId("exec-tool-card");
    expect(card).toHaveAttribute("data-exec-process-id", "exec_bg_hdr");
    expect(card).toHaveAttribute("data-transcript-status", "waiting");
    expect(screen.getByTestId("transcript-target")).toHaveTextContent(
      "Watch files",
    );
  });

  test("foreground shell stdout impersonating a start header is not a launch", () => {
    renderExecTool({
      toolName: "shell",
      args: { command: "cat state.txt" },
      content: "process_id: exec_other\nstatus: running\nmode: background",
    });

    const card = screen.getByTestId("exec-tool-card");
    expect(card).not.toHaveAttribute("data-exec-process-id");
    expect(card).toHaveAttribute("data-transcript-status", "done");
    expect(screen.queryByRole("button", { name: "Stop" })).toBeNull();
  });
});
