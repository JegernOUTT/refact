import React from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  createDefaultChatState,
  render,
  screen,
  within,
} from "../../utils/test-utils";
import type { ChatMessages, ToolCall } from "../../services/refact";
import { pythonApproval } from "../../__tests__/pythonFixtures";
import { buildDisplayItems, type DisplayItem } from "./ChatContentDisplayItems";
import { groupToolRuns, type DisplayItemToolRun } from "./toolRunGroups";
import { ToolRunGroup } from "./ToolRunGroup";
import { CollapsibleStoreProvider } from "./useStoredOpen";
import type { CollapsibleStore } from "./CollapsibleStore";
import {
  TranscriptPresentationContext,
  useTranscriptPresentationState,
  type TranscriptPresentation,
} from "./transcriptPresentation";

function call(id: string, name: string, args: Record<string, unknown> = {}) {
  const toolCall: ToolCall = {
    id,
    index: 0,
    type: "function",
    function: { name, arguments: JSON.stringify(args) },
  };
  return toolCall;
}

function tool(id: string, content: string, failed = false) {
  return {
    role: "tool" as const,
    tool_call_id: id,
    content,
    tool_failed: failed,
  };
}

const QUIET: ChatMessages = [
  { role: "user", content: "go", message_id: "u1" },
  {
    role: "assistant",
    content: "",
    message_id: "a1",
    tool_calls: [
      call("c-cat", "cat", { paths: "a.ts" }),
      call("c-glob", "glob", { pattern: "*.ts" }),
    ],
  },
  tool("c-cat", "a.ts"),
  tool("c-glob", "b.ts"),
  { role: "assistant", content: "Done", message_id: "a2" },
];

function firstRun(messages: ChatMessages): DisplayItemToolRun {
  const run = groupToolRuns(buildDisplayItems(messages, false), [], 100).find(
    (item): item is DisplayItemToolRun => item.type === "tool_run",
  );
  if (!run) throw new Error("expected a work group");
  return run;
}

function renderMember(item: DisplayItem): React.ReactNode {
  if (item.type === "event")
    return (
      <div data-testid="event-member">
        {typeof item.event.content === "string" ? item.event.content : item.key}
      </div>
    );
  if (item.type !== "assistant") return <div>{item.key}</div>;
  return (
    <div data-testid="member">
      {(item.view?.toolCalls ?? []).map((entry) => (
        <span key={entry.id}>{entry.function.name}</span>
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

function Presentation({
  mode,
  children,
}: {
  mode: TranscriptPresentation;
  children: React.ReactNode;
}) {
  const state = useTranscriptPresentationState(mode, "session");
  return (
    <TranscriptPresentationContext.Provider value={state}>
      {children}
    </TranscriptPresentationContext.Provider>
  );
}

function renderGroup(
  messages: ChatMessages,
  mode: TranscriptPresentation,
  setup?: (chat: ReturnType<typeof createDefaultChatState>) => void,
  store = mapStore(),
) {
  const chat = createDefaultChatState();
  const threadId = chat.current_thread_id;
  chat.threads[threadId].thread.messages = messages;
  setup?.(chat);
  const group = firstRun(messages);
  const view = (next: TranscriptPresentation) => (
    <CollapsibleStoreProvider value={store}>
      <Presentation mode={next}>
        <ToolRunGroup
          group={group}
          threadId={threadId}
          renderMember={renderMember}
        />
      </Presentation>
    </CollapsibleStoreProvider>
  );
  const result = render(view(mode), { preloadedState: { chat } });
  return {
    ...result,
    group,
    store,
    switchTo: (next: TranscriptPresentation) => result.rerender(view(next)),
  };
}

afterEach(() => {
  vi.restoreAllMocks();
});

describe("ToolRunGroup presentation modes", () => {
  it("keeps Standard unchanged: collapsed summary from the stored disclosure", () => {
    const { group, store } = renderGroup(QUIET, "standard");
    const toggle = screen.getByTestId("tool-run-toggle");
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(toggle).toHaveAccessibleName("2 calls · cat · glob");
    expect(screen.queryByTestId("tool-run-hidden")).toBeNull();
    expect(screen.queryByTestId("tool-run-members")).toBeNull();
    expect(store.values.get(group.key)).toBe(false);
  });

  it("hides quiet settled work in Focus behind a keyboard-reachable marker", async () => {
    const { user, store, group } = renderGroup(QUIET, "focus");
    expect(screen.queryByTestId("tool-run-toggle")).toBeNull();
    expect(screen.queryByTestId("tool-run-members")).toBeNull();
    expect(screen.queryByTestId("member")).toBeNull();
    const marker = screen.getByRole("button", {
      name: "Show hidden work: 2 calls · cat · glob",
    });
    expect(marker).toHaveTextContent("hidden in Focus");
    expect(screen.getByTestId("tool-run-group")).toHaveAttribute(
      "data-hidden",
      "true",
    );

    marker.focus();
    await user.keyboard("{Enter}");
    const toggle = screen.getByTestId("tool-run-toggle");
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByTestId("tool-run-members")).toHaveTextContent("catglob");
    // Revealing in Focus is a view choice; Standard's disclosure is untouched.
    expect(store.values.get(group.key)).toBe(false);

    await user.click(toggle);
    expect(screen.getByTestId("tool-run-toggle")).toHaveAttribute(
      "aria-expanded",
      "false",
    );
    expect(screen.queryByTestId("tool-run-hidden")).toBeNull();
  });

  it("keeps work that needs an approval actionable in Focus", () => {
    const messages: ChatMessages = [
      {
        role: "assistant",
        message_id: "work",
        content: "",
        tool_calls: [call("pending", "python"), call("ordinary", "glob")],
      },
      tool("ordinary", "ok"),
      { role: "assistant", content: "Waiting", message_id: "a2" },
    ];
    renderGroup(messages, "focus", (chat) => {
      chat.threads[chat.current_thread_id].pythonApprovals = {
        q: { ...pythonApproval, tool_call_id: "pending" },
      };
    });
    expect(screen.queryByTestId("tool-run-hidden")).toBeNull();
    expect(screen.getByTestId("tool-run-toggle")).toHaveAttribute(
      "aria-expanded",
      "false",
    );
    const pinned = screen.getByTestId("tool-run-pinned");
    expect(pinned).toHaveTextContent("python");
    expect(pinned).not.toHaveTextContent("glob");
  });

  it("keeps failures visible in Focus and pins the failure notice", () => {
    const messages: ChatMessages = [
      { role: "user", content: "go", message_id: "u1" },
      {
        role: "assistant",
        content: "",
        message_id: "a1",
        tool_calls: [
          call("c-cat", "cat", { paths: "a.ts" }),
          call("c-bad", "cat", { paths: "missing.ts" }),
        ],
      },
      tool("c-cat", "a.ts"),
      tool("c-bad", "No such file", true),
      {
        role: "event",
        message_id: "ev-fail",
        subkind: "process_completed",
        source: "exec.registry",
        content: "Build failed",
        payload: { process_id: "proc-build", exit_code: 1 },
      },
      { role: "assistant", content: "Done", message_id: "a2" },
    ];
    const { group } = renderGroup(messages, "focus");
    expect(group.members.some((member) => member.type === "event")).toBe(true);
    expect(screen.queryByTestId("tool-run-hidden")).toBeNull();
    expect(screen.getByTestId("tool-run-failed")).toHaveTextContent("2 failed");
    expect(
      within(screen.getByTestId("tool-run-pinned")).getByTestId("event-member"),
    ).toHaveTextContent("Build failed");
  });

  it("does not pin failure notices in Standard", () => {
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
        message_id: "ev-fail",
        subkind: "process_completed",
        source: "exec.registry",
        content: "Build failed",
        payload: { process_id: "proc-build", exit_code: 1 },
      },
      { role: "assistant", content: "Done", message_id: "a2" },
    ];
    renderGroup(messages, "standard");
    expect(screen.getByTestId("tool-run-failed")).toHaveTextContent("1 failed");
    expect(screen.queryByTestId("event-member")).toBeNull();
  });

  it("opens every group in Detailed without rewriting Standard's disclosure", async () => {
    const { user, store, group, switchTo } = renderGroup(QUIET, "detailed");
    const toggle = screen.getByTestId("tool-run-toggle");
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByTestId("tool-run-members")).toHaveTextContent("catglob");
    expect(screen.getByTestId("tool-run-group")).toHaveAttribute(
      "data-presentation",
      "detailed",
    );

    await user.click(toggle);
    expect(screen.getByTestId("tool-run-toggle")).toHaveAttribute(
      "aria-expanded",
      "false",
    );
    expect(store.values.get(group.key)).toBe(false);

    switchTo("standard");
    expect(screen.getByTestId("tool-run-toggle")).toHaveAttribute(
      "aria-expanded",
      "false",
    );
    switchTo("detailed");
    expect(screen.getByTestId("tool-run-toggle")).toHaveAttribute(
      "aria-expanded",
      "true",
    );
    switchTo("focus");
    expect(screen.getByTestId("tool-run-hidden")).toBeInTheDocument();
    switchTo("standard");
    expect(screen.getByTestId("tool-run-toggle")).toHaveAttribute(
      "aria-expanded",
      "false",
    );
  });

  it("restores what the reader opened in Standard after visiting Focus", async () => {
    const { user, switchTo } = renderGroup(QUIET, "standard");
    await user.click(screen.getByTestId("tool-run-toggle"));
    expect(screen.getByTestId("tool-run-toggle")).toHaveAttribute(
      "aria-expanded",
      "true",
    );
    switchTo("focus");
    expect(screen.getByTestId("tool-run-hidden")).toBeInTheDocument();
    switchTo("standard");
    expect(screen.getByTestId("tool-run-toggle")).toHaveAttribute(
      "aria-expanded",
      "true",
    );
  });

  it("reveals a hidden group for a jump to one of its members", () => {
    const chat = createDefaultChatState();
    const threadId = chat.current_thread_id;
    chat.threads[threadId].thread.messages = QUIET;
    const group = firstRun(QUIET);
    const member = group.members[0];
    render(
      <Presentation mode="focus">
        <ToolRunGroup
          group={group}
          threadId={threadId}
          renderMember={renderMember}
          revealKey={member.key}
          revealNonce={1}
        />
      </Presentation>,
      { preloadedState: { chat } },
    );
    expect(screen.queryByTestId("tool-run-hidden")).toBeNull();
    expect(screen.getByTestId("tool-run-toggle")).toHaveAttribute(
      "aria-expanded",
      "true",
    );
  });
});
