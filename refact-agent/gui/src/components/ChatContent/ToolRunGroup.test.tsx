import React from "react";
import { http, HttpResponse } from "msw";
import { server } from "../../utils/mockServer";
import { act } from "react-dom/test-utils";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  createDefaultChatState,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "../../utils/test-utils";
import type {
  ChatMessages,
  PythonRunExtra,
  ToolCall,
} from "../../services/refact";
import { pythonApproval, pythonCall } from "../../__tests__/pythonFixtures";
import { flattenedPythonDeliveryEvent } from "../../__tests__/pythonWireFixtures";
import { ArchivedResults, indexResults } from "./ArchivedResults";
import { ToolContent } from "./ToolsContent";
import { buildDisplayItems, type DisplayItem } from "./ChatContentDisplayItems";
import {
  groupToolRuns,
  joinToolRuns,
  type DisplayItemToolRun,
} from "./toolRunGroups";
import { ToolRunGroup } from "./ToolRunGroup";
import { EventRow } from "./EventRow";
import { setToolUse } from "../../features/Chat/Thread/actions";
import { CollapsibleStoreProvider } from "./useStoredOpen";
import type { CollapsibleStore } from "./CollapsibleStore";
import { revealProcessOutput } from "./revealProcessOutput";
import { ProcessCompletedToasts } from "../../features/Notifications/Toast";
import { processCompleted } from "../../features/Notifications/notificationsSlice";

function call(id: string, name: string, args: Record<string, unknown>) {
  const toolCall: ToolCall = {
    id,
    index: 0,
    type: "function",
    function: { name, arguments: JSON.stringify(args) },
  };
  return toolCall;
}

function tool(
  id: string,
  content: string,
  extra?: Record<string, unknown>,
  failed = false,
): ChatMessages[number] {
  return {
    role: "tool",
    tool_call_id: id,
    content,
    tool_failed: failed,
    ...(extra ? { extra } : {}),
  };
}

const DEV = call("c-dev", "shell", {
  command: "npm run dev",
  run_in_background: true,
});
const BUILD = call("c-build", "shell", {
  command: "npm run build",
  run_in_background: true,
});

function messagesWith(devStatus: "running" | "exited"): ChatMessages {
  return [
    { role: "user", content: "go", message_id: "u1" },
    {
      role: "assistant",
      content: "",
      message_id: "a1",
      tool_calls: [call("c-cat", "cat", { paths: "a.ts" }), DEV, BUILD],
    },
    tool("c-cat", "a.ts"),
    tool("c-dev", "Process started in background", {
      exec: {
        process_id: "proc-dev",
        status: devStatus,
        mode: "background",
        command: "npm run dev",
      },
    }),
    tool("c-build", "Process started in background", {
      exec: {
        process_id: "proc-build",
        status: "failed",
        mode: "background",
        command: "npm run build",
        exit_code: 1,
      },
    }),
    { role: "assistant", content: "Done", message_id: "a2" },
  ];
}

function toolRunOf(messages: ChatMessages): DisplayItemToolRun {
  const run = groupToolRuns(buildDisplayItems(messages, false)).find(
    (item): item is DisplayItemToolRun => item.type === "tool_run",
  );
  if (!run) throw new Error("expected a tool run group");
  return run;
}

function renderMember(item: DisplayItem): React.ReactNode {
  if (item.type !== "assistant") return <div>{item.key}</div>;
  return (
    <div data-testid="member" data-key={item.key}>
      {(item.view?.toolCalls ?? []).map((entry) => (
        <div
          key={entry.id}
          data-exec-process-id={
            entry.id === DEV.id
              ? "proc-dev"
              : entry.id === BUILD.id
                ? "proc-build"
                : undefined
          }
        >
          {entry.function.name}
        </div>
      ))}
    </div>
  );
}

function mapStore(): CollapsibleStore & { values: Map<string, boolean> } {
  const values = new Map<string, boolean>();
  return {
    values,
    get: (key) => values.get(key),
    set: (key, open) => values.set(key, open),
  };
}

function renderGroup(
  devStatus: "running" | "exited",
  store: CollapsibleStore = mapStore(),
) {
  const messages = messagesWith(devStatus);
  const chat = createDefaultChatState();
  const threadId = chat.current_thread_id;
  chat.threads[threadId].thread.messages = messages;
  const group = toolRunOf(messages);
  const view = (
    <CollapsibleStoreProvider value={store}>
      <ToolRunGroup
        group={group}
        threadId={threadId}
        renderMember={renderMember}
      />
    </CollapsibleStoreProvider>
  );
  return { ...render(view, { preloadedState: { chat } }), group, view };
}

function processCards(id: string): Element[] {
  return Array.from(
    document.querySelectorAll(`[data-exec-process-id="${id}"]`),
  );
}

const TRANSCRIPT_SETTLE_MS = 1000;

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("ToolRunGroup", () => {
  it("hydrates shell output in its native spoiler, not when the group opens", async () => {
    const chat = createDefaultChatState();
    const threadId = chat.current_thread_id;
    const first = call("large-run", "shell", { command: "ls" });
    const second = call("small-run", "shell", { command: "pwd" });
    const text = `full output start ${"x".repeat(40_001)} full output end`;
    const messages: ChatMessages = [
      { role: "user", content: "Run tools", message_id: "prompt" },
      {
        role: "assistant",
        content: "",
        message_id: "tool-owner",
        tool_calls: [first, second],
      },
      {
        role: "tool",
        content: "",
        message_id: "large-output",
        tool_call_id: "large-run",
        deferred_output: true,
      },
      tool("small-run", "ok"),
      { role: "assistant", content: "Done", message_id: "answer" },
    ];
    chat.threads[threadId].thread.messages = messages;
    const requested = vi.fn();
    server.use(
      http.get("*/v1/chats/:chatId/messages/:messageId", ({ params }) => {
        requested({ chatId: params.chatId, messageId: params.messageId });
        return HttpResponse.json({
          role: "tool",
          message_id: "large-output",
          tool_call_id: "large-run",
          content: text,
        });
      }),
    );
    const { user, store } = render(
      <ToolRunGroup
        group={toolRunOf(messages)}
        threadId={threadId}
        renderMember={(item) =>
          item.type === "assistant" ? (
            <ToolContent
              toolCalls={item.view?.toolCalls ?? []}
              threadId={threadId}
            />
          ) : null
        }
      />,
      {
        preloadedState: {
          chat,
          config: { host: "vscode", lspPort: 8001, themeProps: {} },
        },
      },
    );
    const toggle = screen.getByTestId("tool-run-toggle");
    expect(toggle).toHaveTextContent("2 calls · shell ×2");
    expect(requested).not.toHaveBeenCalled();
    await user.click(toggle);
    const shell = screen.getAllByTestId("exec-tool-card")[0];
    expect(shell).toHaveTextContent("ls");
    expect(requested).not.toHaveBeenCalled();
    expect(
      screen.queryByRole("button", { name: /(?:un)?load .*output/i }),
    ).toBeNull();
    const shellToggle = within(shell).getAllByTestId("transcript-toggle")[0];
    await user.click(shellToggle);
    await within(shell).findByTestId("exec-truncation-notice");
    await user.click(
      within(shell).getByRole("button", { name: "Copy output" }),
    );
    expect(await navigator.clipboard.readText()).toBe(text);
    expect(within(shell).queryByText("shell full output")).toBeNull();
    expect(requested).toHaveBeenCalledExactlyOnceWith({
      chatId: threadId,
      messageId: "large-output",
    });
    expect(
      store.getState().chat.threads[threadId]?.thread.messages[2]?.content,
    ).toBe("");
    await user.click(toggle);
    expect(
      within(shell).queryByTestId("exec-output-view"),
    ).not.toBeInTheDocument();
    await user.click(toggle);
    await within(shell).findByTestId("exec-truncation-notice");
    expect(requested).toHaveBeenCalledTimes(1);
  });

  it.each(["live", "completed", "delivery", "large"] as const)(
    "pins only explicit Python displays while collapsed (%s)",
    async (kind) => {
      const chat = createDefaultChatState();
      const threadId = chat.current_thread_id;
      const runtime = chat.threads[threadId];
      const script = call("script", "t_python", {
        code: "await update_textdoc()",
        description: "My script",
      });
      const silent = call("silent", "python", {
        code: "print(1)",
        description: "Silent script",
      });
      const diff = {
        file_name: "/project/index.ts",
        file_action: "edit",
        line1: 1,
        line2: 1,
        lines_remove: "old-line\n",
        lines_add: "new-line\n",
      };
      const calls = [
        {
          ...pythonCall,
          tool: "update_textdoc",
          args_preview: '{"path":"/project/index.ts"}',
          status: "ok" as const,
          diffs: [diff],
        },
      ];
      const displays: NonNullable<PythonRunExtra["displays"]> = [
        {
          index: 1,
          kind: "table",
          title: "Explicit table",
          columns: ["A"],
          rows: [[42]],
          truncated: false,
          path: "",
        },
      ];
      const python: PythonRunExtra = {
        schema: 1,
        run_id: "r",
        status: "completed",
        background: kind === "delivery",
        started_at_ms: 1,
        finished_at_ms: 1001,
        workspace_dir: "",
        run_dir: "",
        calls,
        calls_total: 1,
        calls_truncated: false,
        stdout_preview: "print only",
        stdout_bytes: 10,
        result_preview: "return only",
        result_bytes: 11,
        error: null,
        files_read: [],
        files_written: [],
        artifacts: [{ path: "/project/artifact.txt", bytes: 6 }],
        state: {
          restored: false,
          reset_reason: null,
          persisted: true,
          bytes: 0,
        },
        displays,
      };
      if (kind === "live") {
        const run = {
          run_id: "r",
          status: "background" as const,
          background: true,
          started_at_ms: Date.now(),
          calls,
          stdout: "print only",
        };
        runtime.pythonRuns = {
          script: { ...run, displays },
          silent: { ...run, run_id: "silent", calls: [] },
        };
      }
      const messages: ChatMessages = [
        {
          role: "assistant",
          content: "",
          message_id: "a1",
          tool_calls: [script, silent],
        },
        ...(kind === "completed" || kind === "large"
          ? [tool("script", "return only", { python })]
          : []),
        ...(kind === "delivery"
          ? [
              tool("script", "accepted", {
                tool_job: {
                  job_id: "j",
                  chat_id: threadId,
                  tool_name: "t_python",
                  tool_call_id: "script",
                  turn_id: "turn",
                  model: "model",
                  status: "accepted",
                },
              }),
            ]
          : []),
        { role: "assistant", content: "Done", message_id: "a2" },
      ];
      if (kind === "delivery") {
        messages.push({
          role: "event",
          content: "return only",
          message_id: "tool_job:j:1:0",
          source: "tool_job.completed",
          subkind: "system_notice",
          payload: { actor: "tool_completion", job_id: "j" },
          extra: {
            tool_job_result: {
              actor: "tool_completion",
              job_id: "j",
              tool_name: "t_python",
              tool_call_id: "script",
              revision: 1,
              original_role: "tool",
            },
            delivery: { source: "tool_job.completed", id: "tool_job:j:1" },
            python,
          },
        });
      }
      runtime.thread.messages = messages;
      const group =
        kind === "large"
          ? groupToolRuns(buildDisplayItems(messages, false), [], 100)[0]
          : toolRunOf(messages);
      if (group.type !== "tool_run")
        throw new Error("Expected a folded script");
      const { user } = render(
        <ToolRunGroup
          group={group}
          threadId={threadId}
          renderMember={(item) =>
            item.type === "assistant" ? (
              <ToolContent
                toolCalls={item.view?.toolCalls ?? []}
                jobResultsByToolId={item.jobResultsByToolId}
                threadId={threadId}
              />
            ) : null
          }
        />,
        { preloadedState: { chat } },
      );
      const toggle = screen.getByTestId("tool-run-toggle");
      expect(toggle).toHaveAccessibleName(
        kind === "live"
          ? "2 calls · python ×2"
          : "2 calls · update_textdoc · python",
      );
      expect(toggle).not.toHaveTextContent("My script");
      if (kind !== "live") {
        expect(screen.getByTestId("tool-run-duration")).toHaveTextContent("1s");
      }
      const pinned = screen.getByTestId("tool-run-pinned");
      expect(pinned).toContainElement(screen.getByTestId("script-displays"));
      expect(pinned).toHaveTextContent("Explicit table");
      expect(pinned).not.toHaveTextContent(
        /My script|Silent script|index\.ts|new-line|print only|return only|artifact/,
      );
      expect(screen.queryByTestId("script-card")).toBeNull();
      expect(screen.queryByRole("button", { name: "Stop" })).toBeNull();
      await user.click(toggle);
      expect(screen.queryByTestId("tool-run-pinned")).not.toBeInTheDocument();
      expect(screen.getAllByTestId("script-card")).toHaveLength(2);
      expect(screen.getAllByTestId("script-displays")).toHaveLength(1);
      expect(screen.queryByText("@@ -1 +1 @@")).toBeNull();
      await user.click(
        screen.getByRole("button", { name: /^Changes/, expanded: false }),
      );
      expect(screen.getByText("@@ -1 +1 @@")).toBeVisible();
      expect(screen.queryByTestId("script-code")).toBeNull();
      if (kind === "live")
        expect(screen.getAllByRole("button", { name: "Stop" })).toHaveLength(2);
      await user.click(toggle);
      await waitFor(() =>
        expect(
          screen.queryByTestId("tool-run-members"),
        ).not.toBeInTheDocument(),
      );
      expect(screen.getByTestId("tool-run-pinned")).toContainElement(
        screen.getByTestId("script-displays"),
      );
      expect(screen.queryByText("@@ -1 +1 @@")).toBeNull();
    },
  );

  it("reveals only matching member jumps, respects manual collapse and repeats via a new nonce", async () => {
    const messages = messagesWith("exited");
    const chat = createDefaultChatState();
    const threadId = chat.current_thread_id;
    chat.threads[threadId].thread.messages = messages;
    const group = toolRunOf(messages);
    const view = (revealKey: string, revealNonce: number) => (
      <ToolRunGroup
        group={group}
        threadId={threadId}
        renderMember={renderMember}
        revealKey={revealKey}
        revealNonce={revealNonce}
      />
    );
    const { user, rerender } = render(view("other", 1), {
      preloadedState: { chat },
    });
    const toggle = screen.getByTestId("tool-run-toggle");
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    rerender(view("a1", 1));
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByTestId("member").parentElement).toHaveAttribute(
      "data-member-key",
      "a1",
    );
    await user.click(toggle);
    rerender(view("a1", 1));
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    rerender(view("a1", 2));
    expect(toggle).toHaveAttribute("aria-expanded", "true");
  });

  it("uses the tool count and name, never a script description, even on short runs", () => {
    const messages: ChatMessages = [
      {
        role: "assistant",
        content: "",
        tool_calls: [
          call("s", "t_python", {
            description: "Python:  Check\nthe graph\u202e",
            code: "print('private')",
          }),
        ],
      },
      {
        role: "event",
        subkind: "system_notice",
        source: "chat",
        content: "Done",
      },
      { role: "assistant", content: "Reply" },
    ];
    render(
      <ToolRunGroup
        group={toolRunOf(messages)}
        threadId="thread"
        renderMember={renderMember}
      />,
    );
    const toggle = screen.getByRole("button", {
      name: "1 call · python",
    });
    expect(toggle).toHaveAttribute("title", "1 call · python");
    expect(toggle).not.toHaveTextContent(
      /private|script|Check the graph|notice|1×/,
    );
  });

  it("shows one accurate archived work summary and expands all members in order", async () => {
    const python = {
      ...flattenedPythonDeliveryEvent.python,
      description: "Inspect module boundaries",
      started_at_ms: 2_000,
      finished_at_ms: 5_500,
      calls_total: 17,
      calls_truncated: true,
      llm: { calls: 2, input_tokens: 120, output_tokens: 50, models: ["test"] },
      calls: [
        {
          ...pythonCall,
          started_at_ms: 2_100,
          duration_ms: 2_500,
          status: "ok",
        },
      ],
    };
    const messages: ChatMessages = [
      { role: "assistant", message_id: "lead", content: "I’ll look." },
      {
        role: "assistant",
        message_id: "py",
        content: "",
        tool_calls: [call("script", "python", { code: "print('sensitive')" })],
      },
      tool("script", "result", { python }),
      {
        role: "event",
        message_id: "event",
        subkind: "system_notice",
        source: "chat",
        content: "Notice",
        payload: { started_at_ms: 1_000, finished_at_ms: 2_000 },
      },
      {
        role: "assistant",
        message_id: "read",
        content: "",
        tool_calls: [
          {
            ...call("read", "cat", {}),
            started_at_ms: 3_000,
            completed_at_ms: 4_000,
          },
          { ...call("partial", "tree", {}), completed_at_ms: 30_000 },
        ],
      },
      { role: "assistant", message_id: "reply", content: "Done" },
    ];
    const group = groupToolRuns(buildDisplayItems(messages, false), [], 100)[0];
    if (group.type !== "tool_run") throw new Error("expected work group");
    const { user, container } = render(
      <ArchivedResults.Provider value={indexResults(messages)}>
        <ToolRunGroup
          group={group}
          threadId="archived"
          renderMember={renderMember}
        />
      </ArchivedResults.Provider>,
    );
    const toggle = screen.getByRole("button", {
      name: "17 calls · 2 model calls · shell · cat · tree · 14 other calls",
    });
    expect(screen.getByTestId("tool-run-duration")).toHaveTextContent("4.5s");
    expect(container.querySelector("[data-tool-run-count]")).toHaveTextContent(
      "17 calls · 2 model calls",
    );
    expect(toggle).not.toHaveTextContent(
      /sensitive|Inspect module boundaries|script|Ran|Searched|1×/,
    );
    expect(screen.queryByTestId("tool-run-members")).toBeNull();
    await user.click(toggle);
    expect(
      container.querySelector("[data-tool-run-details]"),
    ).toHaveTextContent("4 entries · 4.5s elapsed");
    expect(
      Array.from(container.querySelectorAll("[data-member-key]"), (member) =>
        member.getAttribute("data-member-key"),
      ),
    ).toEqual(["lead", "py", "event", "read"]);
    expect(screen.getByTestId("tool-run-members")).toHaveTextContent("python");
  });

  it("counts historical failures without pulling them out of long groups, keeping live approvals actionable", async () => {
    const messages: ChatMessages = [
      {
        role: "assistant",
        message_id: "work",
        content: "",
        tool_calls: [
          call("pending", "python", {}),
          call("failed", "cat", {}),
          call("ordinary", "glob", {}),
        ],
      },
      tool("failed", "Unable to read", {}, true),
      tool("ordinary", "ok"),
      { role: "assistant", content: "Done" },
    ];
    const chat = createDefaultChatState();
    const threadId = chat.current_thread_id;
    chat.threads[threadId].thread.messages = messages;
    chat.threads[threadId].pythonApprovals = {
      q: { ...pythonApproval, tool_call_id: "pending" },
    };
    const group = groupToolRuns(buildDisplayItems(messages, false), [], 100)[0];
    if (group.type !== "tool_run") throw new Error("expected work group");
    const { user } = render(
      <ToolRunGroup
        group={group}
        threadId={threadId}
        renderMember={renderMember}
      />,
      { preloadedState: { chat } },
    );
    const pinned = screen.getByTestId("tool-run-pinned");
    expect(pinned).toHaveTextContent("python");
    expect(pinned).not.toHaveTextContent("cat");
    expect(pinned).not.toHaveTextContent("glob");
    expect(screen.getByTestId("tool-run-failed")).toHaveTextContent("1 failed");
    await user.click(screen.getByTestId("tool-run-toggle"));
    expect(screen.queryByTestId("tool-run-pinned")).toBeNull();
    expect(screen.getAllByTestId("member")).toHaveLength(1);
    expect(screen.getByTestId("tool-run-members")).toHaveTextContent(
      "pythoncatglob",
    );
  });

  it("keeps live approvals and archived results independent inside a single work summary", async () => {
    const chat = createDefaultChatState();
    const id = chat.current_thread_id;
    const archive: ChatMessages = [
      {
        role: "assistant",
        message_id: "old",
        content: "",
        tool_calls: [
          {
            ...call("overlap", "cat", {}),
            started_at_ms: 1000,
            completed_at_ms: 2000,
          },
          DEV,
        ],
      },
      tool("overlap", "old output", {}, true),
      tool("c-dev", "started", {
        exec: { process_id: "old", status: "running", mode: "background" },
      }),
      {
        role: "event",
        source: "exec",
        subkind: "process_completed",
        content: "Failed",
        payload: { exit_code: 1 },
      },
    ];
    const live: ChatMessages = [
      {
        role: "assistant",
        message_id: "new",
        content: "",
        tool_calls: [
          {
            ...call("overlap", "python", {}),
            started_at_ms: 5000,
            completed_at_ms: 6000,
          },
        ],
      },
      { role: "assistant", message_id: "last", content: "Done" },
    ];
    chat.threads[id].pythonApprovals = {
      q: { ...pythonApproval, tool_call_id: "overlap" },
    };
    chat.threads[id].thread.messages = live;
    const earlier = groupToolRuns(buildDisplayItems(archive, false), [], 100, {
      archived: true,
    })[0];
    const newer = groupToolRuns(buildDisplayItems(live, false), [], 100)[0];
    if (earlier.type !== "tool_run" || newer.type !== "tool_run")
      throw new Error("missing group");
    const group = joinToolRuns(newer, [
      { run: earlier, offset: -4, results: indexResults(archive) },
    ]);
    function Owner() {
      const results = React.useContext(ArchivedResults);
      return (
        <span>
          {results ? String(results.get("overlap")?.content) : "live"}
        </span>
      );
    }
    const { user } = render(
      <ToolRunGroup
        group={group}
        threadId={id}
        renderMember={(item) => (item.type === "assistant" ? <Owner /> : null)}
      />,
      { preloadedState: { chat } },
    );
    expect(screen.getByTestId("tool-run-pinned").textContent).toBe("live");
    expect(screen.getByTestId("tool-run-duration")).toHaveTextContent("5s");
    expect(screen.getByTestId("tool-run-failed")).toHaveTextContent("2 failed");
    await user.click(screen.getByTestId("tool-run-toggle"));
    expect(screen.getByTestId("tool-run-members").textContent).toBe(
      "old outputlive",
    );
  });

  it("starts collapsed with a summary row and no member rows", () => {
    renderGroup("exited");
    const toggle = screen.getByTestId("tool-run-toggle");
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByTestId("tool-run-members")).not.toBeInTheDocument();
    expect(screen.getByTestId("tool-run-summary")).toHaveTextContent(
      "3 calls · shell ×2 · cat",
    );
  });

  it("toggles with click and keyboard and reports aria-expanded", async () => {
    const { user } = renderGroup("exited");
    const toggle = screen.getByTestId("tool-run-toggle");
    await user.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByTestId("tool-run-members")).toBeInTheDocument();
    toggle.focus();
    await user.keyboard("{Enter}");
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    await user.keyboard(" ");
    expect(toggle).toHaveAttribute("aria-expanded", "true");
  });

  it("persists the open state in the collapsible store under run:<key>", async () => {
    const store = mapStore();
    const first = renderGroup("exited", store);
    expect(first.group.key).toBe("run:a1");
    await first.user.click(screen.getByTestId("tool-run-toggle"));
    expect(store.values.get("run:a1")).toBe(true);
    first.unmount();

    renderGroup("exited", store);
    expect(screen.getByTestId("tool-run-toggle")).toHaveAttribute(
      "aria-expanded",
      "true",
    );
  });

  it("counts exec failures from the exit status, not only tool_failed", () => {
    renderGroup("exited");
    expect(screen.getByTestId("tool-run-failed")).toHaveTextContent("1 failed");
  });

  it("uses one summary text for the visible row, tooltip and accessible name", () => {
    const edit = call("c-edit", "update_textdoc", { path: "a.ts" });
    const messages: ChatMessages = [
      { role: "user", content: "go", message_id: "u1" },
      {
        role: "assistant",
        content: "",
        message_id: "a1",
        tool_calls: [edit, call("c-ls", "shell", { command: "ls" })],
      },
      tool("c-edit", "ok"),
      {
        role: "diff",
        content: [
          {
            file_name: "a.ts",
            file_action: "edit",
            line1: 1,
            line2: 1,
            lines_add: "x\n",
            lines_remove: "",
          },
        ],
        tool_call_id: "c-edit",
        message_id: "d1",
      },
      tool("c-ls", "a.ts"),
      { role: "assistant", content: "Done", message_id: "a2" },
    ];
    const chat = createDefaultChatState();
    chat.threads[chat.current_thread_id].thread.messages = messages;
    render(
      <ToolRunGroup
        group={toolRunOf(messages)}
        threadId={chat.current_thread_id}
        renderMember={renderMember}
      />,
      { preloadedState: { chat } },
    );
    const expected = "2 calls · update_textdoc · shell";
    const toggle = screen.getByRole("button", { name: expected });
    expect(toggle).toHaveAttribute("title", expected);
    expect(screen.getByTestId("tool-run-summary")).toHaveTextContent(expected);
  });

  it("does not pin stale background process snapshots in archived work", async () => {
    const messages = messagesWith("running");
    const group = groupToolRuns(
      buildDisplayItems(messages, false),
      [],
      100,
    ).find((item) => item.type === "tool_run");
    if (!group) throw new Error("Expected a work group");
    const { user } = render(
      <ArchivedResults.Provider value={indexResults(messages)}>
        <ToolRunGroup
          group={group}
          threadId="old"
          renderMember={renderMember}
        />
      </ArchivedResults.Provider>,
    );
    expect(screen.queryByTestId("tool-run-pinned")).toBeNull();
    await user.click(screen.getByTestId("tool-run-toggle"));
    expect(processCards("proc-dev")).toHaveLength(1);
  });

  it("pins calls needing the user while collapsed and never mounts them twice", async () => {
    const { user } = renderGroup("running");
    const toggle = screen.getByTestId("tool-run-toggle");
    expect(screen.getByTestId("tool-run-pinned")).toBeInTheDocument();
    expect(processCards("proc-dev")).toHaveLength(1);
    expect(processCards("proc-build")).toHaveLength(0);

    await user.click(toggle);
    expect(screen.queryByTestId("tool-run-pinned")).not.toBeInTheDocument();
    expect(processCards("proc-dev")).toHaveLength(1);

    await user.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(processCards("proc-dev")).toHaveLength(1);

    await waitFor(() =>
      expect(screen.queryByTestId("tool-run-members")).not.toBeInTheDocument(),
    );
    expect(screen.getByTestId("tool-run-pinned")).toBeInTheDocument();
    expect(processCards("proc-dev")).toHaveLength(1);
  });

  it("opens itself for a reveal request and scrolls once the panel settles", () => {
    vi.useFakeTimers();
    const scroll = vi
      .spyOn(Element.prototype, "scrollIntoView")
      .mockImplementation(() => undefined);
    renderGroup("exited");
    const toggle = screen.getByTestId("tool-run-toggle");
    expect(processCards("proc-build")).toHaveLength(0);

    let claimed = false;
    act(() => {
      claimed = revealProcessOutput("proc-build");
    });
    expect(claimed).toBe(true);
    expect(toggle).toHaveAttribute("aria-expanded", "true");

    act(() => {
      vi.advanceTimersByTime(50);
    });
    expect(processCards("proc-build")).toHaveLength(1);
    expect(scroll).not.toHaveBeenCalled();

    const panel = document.getElementById(
      toggle.getAttribute("aria-controls") ?? "",
    );
    if (!panel) throw new Error("expected the group panel");
    act(() => {
      fireEvent.transitionEnd(panel);
    });
    expect(scroll).toHaveBeenCalledTimes(1);
    expect(scroll.mock.contexts[0]).toBe(processCards("proc-build")[0]);
  });

  it("ignores reveal requests for processes it does not own", () => {
    renderGroup("exited");
    expect(revealProcessOutput("proc-other")).toBe(false);
    expect(screen.getByTestId("tool-run-toggle")).toHaveAttribute(
      "aria-expanded",
      "false",
    );
  });

  it("opens the owning collapsed group from the process toast View button", async () => {
    const messages = messagesWith("exited");
    const chat = createDefaultChatState();
    const threadId = chat.current_thread_id;
    chat.threads[threadId].thread.messages = messages;
    const { store, user } = render(
      <>
        <ToolRunGroup
          group={toolRunOf(messages)}
          threadId={threadId}
          renderMember={renderMember}
        />
        <ProcessCompletedToasts />
      </>,
      { preloadedState: { chat } },
    );
    act(() => {
      store.dispatch(
        processCompleted({
          chat_id: threadId,
          seq: "1",
          type: "process_completed",
          process_id: "proc-build",
          status: "failed",
          exit_code: 1,
          short_description: "Build",
          mode: "background",
        }),
      );
    });
    await user.click(await screen.findByRole("button", { name: "View" }));
    await waitFor(() =>
      expect(screen.getByTestId("tool-run-toggle")).toHaveAttribute(
        "aria-expanded",
        "true",
      ),
    );
    expect(processCards("proc-build")).toHaveLength(1);
  });

  it("pins a generic tool rendered as an exec card while its process is live", () => {
    const runner = call("c-runner", "custom_runner", { target: "dev" });
    const messages: ChatMessages = [
      { role: "user", content: "go", message_id: "u1" },
      {
        role: "assistant",
        content: "",
        message_id: "a1",
        tool_calls: [call("c-cat", "cat", { paths: "a.ts" }), runner],
      },
      tool("c-cat", "a.ts"),
      tool("c-runner", "started", {
        exec: {
          process_id: "proc-runner",
          status: "running",
          mode: "background",
        },
      }),
      { role: "assistant", content: "Done", message_id: "a2" },
    ];
    const chat = createDefaultChatState();
    chat.threads[chat.current_thread_id].thread.messages = messages;
    render(
      <ToolRunGroup
        group={toolRunOf(messages)}
        threadId={chat.current_thread_id}
        renderMember={renderMember}
      />,
      { preloadedState: { chat } },
    );
    const pinned = screen.getByTestId("tool-run-pinned");
    expect(pinned).toHaveTextContent("custom_runner");
    expect(pinned).not.toHaveTextContent("cat");
  });

  it("re-opens a closing group instead of scrolling to its fading card", () => {
    vi.useFakeTimers();
    const scroll = vi
      .spyOn(Element.prototype, "scrollIntoView")
      .mockImplementation(() => undefined);
    renderGroup("exited");
    const toggle = screen.getByTestId("tool-run-toggle");
    fireEvent.click(toggle);
    act(() => {
      vi.advanceTimersByTime(TRANSCRIPT_SETTLE_MS);
    });
    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(processCards("proc-build")).toHaveLength(1);

    let claimed = false;
    act(() => {
      claimed = revealProcessOutput("proc-build");
    });
    expect(claimed).toBe(true);
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(scroll).not.toHaveBeenCalled();
  });

  it("drops a pending reveal when the group is closed before it settles", () => {
    vi.useFakeTimers();
    const scroll = vi
      .spyOn(Element.prototype, "scrollIntoView")
      .mockImplementation(() => undefined);
    renderGroup("exited");
    const toggle = screen.getByTestId("tool-run-toggle");
    act(() => {
      revealProcessOutput("proc-build");
    });
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    fireEvent.click(toggle);
    act(() => {
      vi.advanceTimersByTime(TRANSCRIPT_SETTLE_MS);
    });
    fireEvent.click(toggle);
    act(() => {
      vi.advanceTimersByTime(TRANSCRIPT_SETTLE_MS);
    });
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(scroll).not.toHaveBeenCalled();
  });

  it("summarizes folded notices and keeps their actions working when expanded", async () => {
    const messages: ChatMessages = [
      { role: "user", content: "go", message_id: "u1" },
      {
        role: "assistant",
        content: "",
        message_id: "a1",
        tool_calls: [call("c-cat", "cat", { paths: "a.ts" })],
      },
      tool("c-cat", "a.ts"),
      {
        role: "event",
        message_id: "ev-proc",
        subkind: "process_completed",
        source: "exec.registry",
        content: "Build finished",
        payload: { process_id: "proc-elsewhere", exit_code: 0 },
      },
      {
        role: "event",
        message_id: "ev-cron",
        subkind: "cron_fire",
        source: "scheduler.cron",
        content: "Nightly run fired",
        payload: { task_id: "task-1" },
      },
      { role: "assistant", content: "Done", message_id: "a2" },
    ];
    const chat = createDefaultChatState();
    chat.threads[chat.current_thread_id].thread.messages = messages;
    const onOpenOutput = vi.fn();
    const renderWithEvents = (item: DisplayItem) =>
      item.type === "event" ? (
        <EventRow
          event={item.event}
          run={item.run}
          onOpenProcessOutput={onOpenOutput}
        />
      ) : (
        renderMember(item)
      );
    const { store, user } = render(
      <ToolRunGroup
        group={toolRunOf(messages)}
        threadId={chat.current_thread_id}
        renderMember={renderWithEvents}
      />,
      { preloadedState: { chat } },
    );
    const expected = "1 call · cat";
    const toggle = screen.getByRole("button", { name: expected });
    expect(toggle).toHaveAttribute("title", expected);
    expect(screen.getByTestId("tool-run-summary")).toHaveTextContent(expected);
    expect(screen.queryByTestId("event-row")).not.toBeInTheDocument();

    await user.click(toggle);
    const rows = within(screen.getByTestId("tool-run-members")).getAllByTestId(
      "event-row",
    );
    expect(rows).toHaveLength(2);
    for (const row of rows) {
      await user.click(within(row).getByTestId("transcript-toggle"));
    }
    await user.click(screen.getByRole("button", { name: "Open output" }));
    expect(onOpenOutput).toHaveBeenCalledWith("proc-elsewhere");
    await user.click(screen.getByRole("button", { name: "Open scheduler" }));
    expect(store.getState().pages.at(-1)).toEqual({
      name: "scheduler",
      taskId: "task-1",
    });
  });

  it("does not re-derive call flags on unrelated store updates", () => {
    const parse = vi.spyOn(JSON, "parse");
    const callArgs = new Set(
      [DEV, BUILD].map((item) => item.function.arguments),
    );
    const argParses = () =>
      parse.mock.calls.filter(([text]) => callArgs.has(text)).length;
    const { store } = renderGroup("running");
    const before = argParses();
    expect(before).toBeGreaterThan(0);
    act(() => {
      store.dispatch(setToolUse("agent"));
      store.dispatch(setToolUse("explore"));
    });
    expect(argParses()).toBe(before);
  });
});
