import { afterEach, describe, expect, it, vi } from "vitest";
import { waitFor, within } from "@testing-library/react";
import { act } from "react-dom/test-utils";
import { applyChatEvent } from "../../features/Chat/Thread/actions";
import { selectCurrentThreadId } from "../../features/Chat/Thread/selectors";
import { DEDICATED_TOOL_CARD_NAMES } from "../Tools/AgenticTool/agenticFamilies";
import {
  launchPreviewCall,
  launchPreviewReceipt,
} from "../Tools/AgenticTool/launchFixtures";
import {
  createDefaultChatState,
  fireEvent,
  render,
  screen,
  sentUserMessages,
} from "../../utils/test-utils";
import type {
  BackgroundAgentSummary,
  PendingQuestionSet,
  PythonCallRecord,
  PythonRunExtra,
  ChatMessages,
  ExecToolMetadata,
  ToolCall,
  ToolEnrichment,
  ToolMessage,
} from "../../services/refact/types";
import { ToolContent } from "./ToolsContent";
import { ShowInTraceContext } from "./ShowInTraceContext";
import { pythonCall } from "../../__tests__/pythonFixtures";
import * as chatCommands from "../../services/refact/chatCommands";
import { formatAgentActionCommand } from "./AgentStatusModel";
import { normalizePythonCallRecord } from "../../services/refact/types";
import { PYTHON_NATIVE_RESULT_TOOLS } from "./renderDedicatedToolCard";

const CHECK_AGENTS_OUTPUT = `⚠️  Alerts: 1 stuck (>15min), 0 failed, 0 needing approval

P0 🔄  T-1   implement-render       | generating |  3m ago | last: cat
P1 🔴  T-2   fix-tests              | STUCK 18m   | needs attention
showing 2 of 2; no more pages
`;

const AGENT_PULSE_OUTPUT = `# Agent Pulse: T-29

**Card:** check-agents redesign
**State:** 🔄 generating response
**Last activity:** 3m ago
**Tokens used:** ~38k / 200k
**Currently editing:** src/tools/tool_check_agents.rs

## Last assistant message
> Adding sticky alerts logic...

## Last tool call
\`patch(path="src/tools/tool_check_agents.rs")\`
`;

const AGENT_DIFF_OUTPUT = [
  "# Agent Diff for T-29",
  "",
  "**Card:** check-agents redesign",
  "**Branch:** refact/task/T-29-agent",
  "**Base:** commit abc123",
  "",
  "```diff",
  "diff --git a/src/file.ts b/src/file.ts",
  "index 1111111..2222222 100644",
  "--- a/src/file.ts",
  "+++ b/src/file.ts",
  "@@ -1 +1 @@",
  "-old line",
  "+new line",
  "```",
].join("\n");

const DOC_LIST_OUTPUT = [
  "| slug | name | kind | pinned | version | updated_at |",
  "|---|---|---|---|---:|---|",
  "| main-plan | Main Plan | plan | true | 3 | 2026-05-22T10:00:00Z |",
].join("\n");

const DOC_GET_OUTPUT = [
  "---",
  "name: Main Plan",
  "slug: main-plan",
  "kind: plan",
  "pinned: true",
  "version: 3",
  "---",
  "",
  "# Main Plan",
  "",
  "- Ship document renderer",
].join("\n");

function structuredFinalReport(success: boolean) {
  return JSON.stringify({
    summary: "Added routing tests.",
    success,
    files_changed: ["src/components/ChatContent/ToolsContent.test.tsx"],
    tests_added_or_updated: ["ToolsContent.test.tsx"],
    verification: [
      {
        command: "npm run test -- ToolsContent --run",
        exit_code: 0,
        passed: true,
        output_tail: "passed",
      },
    ],
    followup_cards: [],
    risks: [],
    assumptions: [],
  });
}

const STRUCTURED_FINAL_REPORT = structuredFinalReport(true);

const TASK_DONE_OUTPUT = JSON.stringify({
  type: "task_done",
  summary: "Task completed",
  report: "Done",
  files_changed: ["src/file.ts"],
});

function makeToolCall(
  name: string,
  id: string,
  args: Record<string, unknown> = {},
): ToolCall {
  return {
    id,
    index: 0,
    type: "function",
    function: {
      name,
      arguments: JSON.stringify(args),
    },
  };
}

function makeToolMessage(
  id: string,
  content: string,
  extra?: ExecToolMetadata,
  enrichment?: ToolEnrichment,
): ToolMessage {
  return {
    role: "tool",
    tool_call_id: id,
    content,
    tool_failed: false,
    extra:
      extra ?? enrichment
        ? {
            ...(extra ? { exec: extra } : {}),
            ...(enrichment ? { tool_enrichment: enrichment } : {}),
          }
        : undefined,
  };
}

function renderToolContent(
  name: string,
  content: string,
  options: {
    args?: Record<string, unknown>;
    extra?: ExecToolMetadata;
    enrichment?: ToolEnrichment;
    resultExtra?: Record<string, unknown>;
    failed?: boolean;
    missing?: boolean;
    busy?: boolean;
    backgroundAgents?: Record<string, BackgroundAgentSummary>;
    pendingQuestions?: PendingQuestionSet[];
  } = {},
) {
  const id = `call-${name.replace(/[^a-z0-9]+/gi, "-")}`;
  const chat = createDefaultChatState();
  const runtime = chat.threads[chat.current_thread_id];
  // eslint-disable-next-line @typescript-eslint/no-unnecessary-condition
  if (!runtime) throw new Error("missing test thread");
  runtime.streaming = options.busy === true;
  runtime.waiting_for_response = false;
  runtime.settings_revision = "r0";
  runtime.background_agents = options.backgroundAgents ?? {};
  runtime.thread.pending_questions = options.pendingQuestions;
  const message = makeToolMessage(
    id,
    content,
    options.extra,
    options.enrichment,
  );
  if (options.resultExtra) message.extra = options.resultExtra;
  message.tool_failed = options.failed === true;
  const call = makeToolCall(name, id, options.args);
  runtime.thread.messages = options.missing
    ? [{ role: "assistant", content: "", tool_calls: [call] }]
    : [message];

  return render(<ToolContent toolCalls={[call]} />, {
    preloadedState: { chat },
  });
}

function nestedCall(
  name: string,
  content: string,
  args: Record<string, unknown> = {},
): PythonCallRecord {
  const callId = `nested-${name}`;
  return {
    ...pythonCall,
    tool: name,
    call_id: callId,
    status: "ok",
    args_preview: "{}",
    summary: "Preview only",
    native: {
      tool_call_id: callId,
      name,
      arguments: JSON.stringify(args),
      content,
      extra: null,
      tool_failed: null,
    },
  };
}

function renderPythonResult(calls: PythonCallRecord[], code = "pass") {
  const python: PythonRunExtra = {
    schema: 1,
    run_id: "nested-tools",
    status: "completed",
    background: false,
    started_at_ms: 1,
    finished_at_ms: 2,
    workspace_dir: "",
    run_dir: "",
    calls,
    calls_total: calls.length,
    calls_truncated: false,
    stdout_preview: "",
    stdout_bytes: 0,
    result_preview: "",
    result_bytes: 0,
    error: null,
    files_read: [],
    files_written: [],
    artifacts: [],
    state: { restored: false, reset_reason: null, persisted: false, bytes: 0 },
  };
  const view = renderToolContent("python", "Python result", {
    args: { code },
    resultExtra: { python },
  });
  fireEvent.click(
    within(screen.getByTestId("script-card")).getByTestId("transcript-toggle"),
  );
  return view;
}

describe("ToolsContent Python calls", () => {
  afterEach(() => vi.restoreAllMocks());

  it("matches exactly the engine's 80 native nested tool result names", () => {
    const expected = `
      subagent agent_message agent_list agents_overview agent_status agent_result
      agent_approval agent_lifecycle agent_mailbox agent_peer_grant agent_cancel
      team_seat team_role_grant spawn_agent spawn_ab spawn_agents_batch check_agents wait_agents
      restart_agent resume_agent pause_agent cancel_agent assign_agent merge_agent
      merge_ready_in_order pick_ab_winner task_broadcast agent_steer agent_ask_planner
      planner_reply agent_update agent_complete agent_fail agent_chat_summary task_overview
      task_questions_list task_start task_verify_card board_get board_create board_create_batch
      board_update board_move board_delete ready_cards board_claim board_discover finalize_card
      task_board_authority mark_done mark_done_batch mark_failed mark_failed_batch doc_create
      doc_update doc_append doc_delete doc_pin doc_history task_mem_save task_mem_get
      task_mem_search task_mem_inbox task_mem_pin task_mem_archive task_mem_unarchive
      task_mem_triage_done agent_pulse agent_diff doc_list doc_get knowledge create_knowledge
      search_trajectories get_trajectory_context search_pattern search_symbol_definition glob
      web_search web
    `;
    expect(PYTHON_NATIVE_RESULT_TOOLS.size).toBe(80);
    expect(PYTHON_NATIVE_RESULT_TOOLS).toEqual(
      new Set(expected.trim().split(/\s+/u)),
    );
  });

  it("uses dedicated check_agents actions for the nested result’s card IDs", async () => {
    const send = vi
      .spyOn(chatCommands, "sendCapturedUserMessage")
      .mockResolvedValue({
        status: "queued",
        client_request_id: "fixture",
      });
    const record = {
      ...nestedCall("check_agents", CHECK_AGENTS_OUTPUT),
      line: 1,
    };
    const { store } = renderPythonResult([record], "await check_agents()");
    fireEvent.click(
      screen.getByRole("button", { name: /check_agents/u, expanded: false }),
    );
    const card = within(screen.getByTestId("agent-status-view"));
    const pulse = card.getByRole("button", { name: "View pulse T-1" });
    const diff = card.getByRole("button", { name: "View diff T-1" });
    const steer = card.getByRole("button", { name: "Steer T-1" });
    const cancel = card.getByRole("button", { name: "Cancel agent T-1" });
    expect(diff).toBeEnabled();
    expect(steer).toBeEnabled();
    expect(cancel).toBeEnabled();
    fireEvent.click(pulse);
    await waitFor(() =>
      expect(sentUserMessages(send)).toContainEqual(
        expect.objectContaining({
          chatId: selectCurrentThreadId(store.getState()),
          type: "user_message",
          content: formatAgentActionCommand("pulse", "T-1"),
          priority: true,
          client_message_id: expect.any(String) as unknown,
        }),
      ),
    );
  });

  it("shows the compact nested board receipt with the reported revision", () => {
    renderPythonResult([
      nestedCall("board_get", "rev: 42\ncards: []", {
        filter: { column: "planned" },
      }),
    ]);
    const board = screen.getByTestId("agentic-tool");
    expect(board).toHaveAttribute("data-tool", "board_get");
    const card = within(board);
    fireEvent.click(card.getByTestId("transcript-toggle"));
    expect(card.getByText("Board revision")).toBeVisible();
    expect(card.getByText("42")).toBeVisible();
  });

  it("keeps the generic row for unknown tools even when they have a native payload", () => {
    renderPythonResult([nestedCall("unknown_tool", "Structured result")]);
    fireEvent.click(screen.getByRole("button", { name: /unknown_tool/u }));
    expect(screen.getByText("Preview only")).toBeVisible();
    expect(screen.queryByText("Structured result")).not.toBeInTheDocument();
  });

  it.each(["agent_message", "t_check_agents"])(
    "keeps the generic row for %s despite a matching native payload",
    (name) => {
      renderPythonResult([nestedCall(name, "Structured result")]);
      expect(screen.queryByTestId("agentic-tool")).not.toBeInTheDocument();
      expect(screen.queryByTestId("agent-status-view")).not.toBeInTheDocument();
      fireEvent.click(screen.getByRole("button", { name: new RegExp(name) }));
      expect(screen.getByText("Preview only")).toBeVisible();
      expect(screen.queryByText("Structured result")).not.toBeInTheDocument();
    },
  );

  it("drops a mismatched native payload and keeps the generic row", () => {
    const record = nestedCall("check_agents", CHECK_AGENTS_OUTPUT);
    const decoded = normalizePythonCallRecord({
      ...record,
      native: { ...record.native, tool_call_id: "different-id" },
    });
    expect(decoded).toEqual({ ...record, native: undefined });
    if (!decoded) throw new Error("expected the generic record");
    renderPythonResult([decoded]);
    expect(screen.queryByTestId("agent-status-view")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: /check_agents/u })).toBeVisible();
  });

  it("keeps rendering the native agent card’s result from Redux", () => {
    renderToolContent("check_agents", CHECK_AGENTS_OUTPUT);
    const card = within(screen.getByTestId("agent-status-view"));
    expect(card.getByText("implement-render")).toBeVisible();
    expect(card.getByRole("button", { name: "Steer T-1" })).toBeEnabled();
  });
});

function openToolCard() {
  fireEvent.click(screen.getByRole("button", { expanded: false }));
}

describe("ToolsContent routing", () => {
  it("associates row timing and trace actions with the right tool, even after hidden calls", () => {
    const calls = [
      makeToolCall("activate_skill", "hidden"),
      {
        ...makeToolCall("cat", "read", { paths: "notes.md" }),
        started_at_ms: 300,
        completed_at_ms: 625,
      },
      {
        ...makeToolCall("tree", "files", { path: "src" }),
        started_at_ms: 999,
        completed_at_ms: 929,
      },
    ];
    const chat = createDefaultChatState();
    chat.threads[chat.current_thread_id].thread.messages = [
      makeToolMessage("read", "notes"),
      makeToolMessage("files", "files"),
    ];
    const trace = vi.fn();
    const { container } = render(
      <ShowInTraceContext.Provider value={trace}>
        <ToolContent toolCalls={calls} />
      </ShowInTraceContext.Provider>,
      { preloadedState: { chat } },
    );
    const row = container.querySelector<HTMLElement>(
      '[data-trajectory-tool="read"]',
    );
    if (!row) throw new Error("missing tool row");
    expect(screen.getByTestId("transcript-timing")).toHaveTextContent("325 ms");
    expect(row).toContainElement(screen.getByTestId("transcript-timing"));
    expect(
      container.querySelector('[data-trajectory-tool="files"]'),
    ).not.toHaveTextContent("ms");
    expect(screen.queryByRole("button", { name: "Show in trace" })).toBeNull();
    fireEvent.click(within(row).getByTestId("transcript-toggle"));
    fireEvent.click(within(row).getByRole("button", { name: "Show in trace" }));
    expect(trace).toHaveBeenCalledWith("read");
  });

  it("missing results follow only their owning busy call group and remain unknown in idle or absent sessions", () => {
    const chat = createDefaultChatState();
    const currentThreadId = chat.current_thread_id;
    const generic = makeToolCall("unknown_tool", "pending-generic");
    const tasks = makeToolCall("tasks_set", "pending-tasks");
    const shell = makeToolCall("process_start", "pending-shell", {
      command: "echo ready",
    });
    const calls = [generic, tasks, shell];
    const runtime = chat.threads[currentThreadId];
    runtime.streaming = true;
    runtime.thread.messages = [
      { role: "assistant", content: "", tool_calls: calls },
    ];
    const owner = "rendered-owner";
    chat.threads[owner] = {
      ...runtime,
      thread: { ...runtime.thread, id: owner },
    };
    runtime.streaming = false;
    runtime.thread.messages = [
      makeToolMessage("pending-generic", "Other thread result"),
    ];
    const { store, container, rerender } = render(
      <ToolContent toolCalls={calls} threadId={owner} />,
      { preloadedState: { chat } },
    );
    expect(container.querySelectorAll('[data-status="running"]')).toHaveLength(
      3,
    );
    expect(screen.queryByText("No result")).toBeNull();
    act(() => {
      store.dispatch(
        applyChatEvent({
          type: "message_added",
          chat_id: owner,
          seq: "1",
          index: 1,
          message: makeToolMessage("pending-generic", "Recorded live result"),
        }),
      );
    });
    expect(container.querySelectorAll('[data-status="running"]')).toHaveLength(
      2,
    );
    expect(container.querySelectorAll('[data-status="success"]')).toHaveLength(
      1,
    );
    act(() => {
      store.dispatch(
        applyChatEvent({
          type: "runtime_updated",
          chat_id: owner,
          seq: "2",
          state: "idle",
        }),
      );
    });
    expect(container.querySelectorAll('[data-status="running"]')).toHaveLength(
      0,
    );
    expect(screen.getAllByText("No result").length).toBeGreaterThanOrEqual(1);
    expect(screen.getByTestId("exec-status-unknown")).toBeInTheDocument();
    act(() => {
      store.dispatch(
        applyChatEvent({
          type: "message_added",
          chat_id: owner,
          seq: "3",
          index: 2,
          message: {
            role: "assistant",
            content: "New response",
            tool_calls: [makeToolCall("unknown_tool", "new-call")],
          },
        }),
      );
      store.dispatch(
        applyChatEvent({
          type: "runtime_updated",
          chat_id: owner,
          seq: "4",
          state: "executing_tools",
        }),
      );
    });
    expect(container.querySelectorAll('[data-status="running"]')).toHaveLength(
      0,
    );
    rerender(<ToolContent toolCalls={calls} threadId="unknown-session" />);
    expect(container.querySelectorAll('[data-status="running"]')).toHaveLength(
      0,
    );
    expect(screen.getAllByText("No result").length).toBeGreaterThanOrEqual(2);
  });

  it.each([
    ["check_agents", CHECK_AGENTS_OUTPUT, "agent-status-view"],
    ["agent_pulse", AGENT_PULSE_OUTPUT, "agent-pulse-view"],
    ["agent_diff", AGENT_DIFF_OUTPUT, "agent-diff-view"],
    ["doc_list", DOC_LIST_OUTPUT, "task-documents-view"],
    ["doc_get", DOC_GET_OUTPUT, "task-documents-view"],
    ["agent_finish", STRUCTURED_FINAL_REPORT, "final-report-tool"],
    ["task_done", TASK_DONE_OUTPUT, "task-done-tool"],
    ["process_start", "Process started", "exec-tool-process_start"],
    ["process_list", "Processes", "exec-tool-process_list"],
    ["process_read", "Process output", "exec-tool-process_read"],
    ["process_kill", "Process killed", "exec-tool-process_kill"],
    ["process_wait", "Process wait completed", "exec-tool-process_wait"],
    ["unknown_tool", "unknown result", "generic-tool"],
  ])("routes %s to %s", (name, content, testId) => {
    const { container } = renderToolContent(name, content);

    expect(screen.getByTestId(testId)).toBeInTheDocument();
    if (name === "task_done") {
      expect(container.querySelector('[data-density="compact"]')).toBeNull();
      expect(screen.getByTestId("task-done-tool")).toHaveAttribute(
        "data-transcript-item",
        "true",
      );
    }
  });

  it.each(["structured", "legacy"])(
    "renders the full %s task_done report inline without opening a spoiler",
    async (format) => {
      const report = `# Full task report\n\n${"Evidence preserved. ".repeat(
        80,
      )}\n\nEND OF REPORT`;
      const content =
        format === "structured"
          ? JSON.stringify({
              type: "task_done",
              summary: "Task report received",
              report,
              files_changed: ["src/file.ts"],
            })
          : report;
      const { container } = renderToolContent("task_done", content);
      fireEvent.click(screen.getByTestId("transcript-toggle"));

      const heading = await screen.findByRole("heading", {
        name: "Full task report",
      });
      expect(heading).toBeVisible();
      expect(heading.closest("[inert], [aria-hidden='true']")).toBeNull();
      expect(screen.getByText("END OF REPORT")).toBeVisible();
      expect(screen.queryByText("More details")).not.toBeInTheDocument();
      expect(container.querySelector('[data-density="compact"]')).toBeNull();
      expect(screen.getByTestId("transcript-clamp")).toBeInTheDocument();
      expect(screen.getByRole("button", { name: "Copy report" })).toBeVisible();
      if (format === "structured") {
        expect(screen.getByText("file.ts")).toBeVisible();
      }
    },
  );

  it("keeps agent diff specialized when native Git metadata is present", () => {
    renderToolContent("agent_diff", AGENT_DIFF_OUTPUT, {
      enrichment: {
        schema_version: 1,
        references: [
          {
            kind: "git",
            target: "workspace",
            provenance: "native",
            status: "available",
            details: { short_sha: "abc1234", scope: "card:T-54:stat" },
          },
        ],
      },
    });

    expect(screen.getByTestId("agent-diff-view")).toBeInTheDocument();
    expect(screen.queryByTestId("generic-tool")).not.toBeInTheDocument();
  });

  it.each([
    "code_health",
    "git_risk",
    "code_why",
    "codegraph_overview",
    "code_duplication",
    "code_map",
    "security_scan",
    "pr_blast",
    "dead_code",
    "design_system",
    "ui_probe",
    "mark_elements",
    "contrast_audit",
    "image_region",
    "visual_diff",
  ])("routes %s to EngineAnalysisTool", (name) => {
    renderToolContent(
      name,
      JSON.stringify({ tool: name, summary: "Analysis" }),
    );

    expect(screen.getByTestId("engine-analysis-tool")).toBeInTheDocument();
    expect(screen.queryByTestId("generic-tool")).not.toBeInTheDocument();
  });

  it("renders design-tool image artifacts inside the analysis card", () => {
    renderToolContent(
      "visual_diff",
      JSON.stringify({
        tool: "visual_diff",
        summary: "Changed 2 pixels",
        changed_pixels: 2,
        changed_percent: 0.5,
        regions: [],
        artifact: {
          kind: "image",
          mime: "image/png",
          data: "cG5n",
          width: 2,
          height: 2,
          bytes: 3,
        },
      }),
    );

    openToolCard();
    expect(screen.getByTestId("artifacts-panel")).toBeInTheDocument();
  });

  it("renders security_scan summary instead of GenericTool fallback", () => {
    renderToolContent(
      "security_scan",
      JSON.stringify({
        tool: "security_scan",
        summary: "Security scan",
        path: "src/server.ts",
        lang: "TypeScript",
        finding_count: 2,
        counts: { Critical: 1, High: 0, Medium: 1, Low: 0 },
        findings: [
          {
            rule: "dangerous-eval",
            severity: "Critical",
            line: 12,
            snippet: "eval(userInput)",
          },
          {
            rule: "insecure-random",
            severity: "Medium",
            line: 20,
            snippet: "Math.random()",
          },
        ],
        omitted: 0,
      }),
    );

    expect(screen.getByTestId("engine-analysis-tool")).toBeInTheDocument();
    expect(screen.queryByTestId("generic-tool")).not.toBeInTheDocument();
    openToolCard();
    expect(screen.getAllByText("dangerous-eval").length).toBeGreaterThan(0);
    expect(screen.getAllByText("Critical").length).toBeGreaterThan(0);
    expect(screen.getAllByText("eval(userInput)").length).toBeGreaterThan(0);
  });

  it("renders pr_blast summary with reviewers and impact kinds", () => {
    renderToolContent(
      "pr_blast",
      JSON.stringify({
        tool: "pr_blast",
        summary: "Blast radius",
        max_depth: 3,
        changed_files: ["src/main.rs", "src/router.ts"],
        directly_impacted: [
          {
            path: "src/app.rs",
            symbol: "renderApp",
            distance: 1,
            via: "calls",
            kind: "behavioral",
          },
        ],
        transitively_impacted: [
          {
            path: "src/state.ts",
            symbol: "createStore",
            distance: 2,
            via: "inherits",
            kind: "structural",
          },
        ],
        impacted_file_count: 2,
        risk_score: 0.62,
        suggested_reviewers: [{ author: "ada@example.com", score: 0.95 }],
        index_state: { queued: 3 },
        partial: true,
        warning: "index still building",
      }),
    );

    expect(screen.getByTestId("engine-analysis-tool")).toBeInTheDocument();
    expect(screen.queryByTestId("generic-tool")).not.toBeInTheDocument();
    openToolCard();
    expect(screen.getAllByText("index still building").length).toBeGreaterThan(
      0,
    );
    expect(screen.getAllByText("structural").length).toBeGreaterThan(0);
    expect(screen.getAllByText(/ada@example.com/).length).toBeGreaterThan(0);
  });

  it("renders dead_code confidence preview", () => {
    renderToolContent(
      "dead_code",
      JSON.stringify({
        tool: "dead_code",
        summary: "Dead code",
        entries: [
          {
            name: "unusedHelper",
            path: "src/unused.ts",
            line: 42,
            reason: "unreachable",
            confidence: 0.91,
            git_recency: 400,
            incoming_edges: 0,
          },
        ],
        shown: 1,
        total_candidates: 4,
        index_state: {
          queued: 0,
          dirty_paths: 0,
          pending_refs: 0,
          cross_file_edges: 10,
          cross_file_ready: true,
        },
        partial: false,
      }),
    );

    expect(screen.getByTestId("engine-analysis-tool")).toBeInTheDocument();
    expect(screen.queryByTestId("generic-tool")).not.toBeInTheDocument();
    openToolCard();
    expect(screen.getAllByText("unusedHelper").length).toBeGreaterThan(0);
    expect(screen.getAllByText("0.91").length).toBeGreaterThan(0);
  });
  it("renders git_risk as a structured report instead of a raw text dump", () => {
    renderToolContent(
      "git_risk",
      JSON.stringify({
        tool: "git_risk",
        summary: "Git risk",
        commits_analyzed: 1000,
        agent_authored_pct: 0.02,
        hotspots: [
          {
            path: "src/app.rs",
            churn: 67,
            risk: 0.8,
            churn_risk: 0.8,
            churn_percentile: 1,
            temporal_score: 106.2,
            change_entropy: 1,
            change_entropy_pct: 1,
            bus_factor: 2,
            ownership_risk: true,
            knowledge_loss: false,
          },
        ],
        ownership: [],
        co_change: [],
        coupling: [],
        reviewers: [],
        findings: [
          {
            path: "src/app.rs",
            biomarker: "change_entropy",
            category: "git",
            dimension: "defect",
            severity: "Critical",
            line: 1,
            detail: "change entropy pct 1.00 across 67 commits",
          },
        ],
        recent_commit_risks: [],
      }),
    );

    openToolCard();
    expect(screen.getByTestId("analysis-report")).toBeInTheDocument();
    expect(screen.getAllByText("churn 67").length).toBeGreaterThan(0);
    expect(screen.getAllByText("ownership-risk").length).toBeGreaterThan(0);
    expect(screen.getAllByText("Critical").length).toBeGreaterThan(0);
    expect(
      screen.getAllByText("change entropy pct 1.00 across 67 commits").length,
    ).toBeGreaterThan(0);
  });

  it("renders codegraph_overview counts as a metric grid", () => {
    renderToolContent(
      "codegraph_overview",
      JSON.stringify({
        tool: "codegraph_overview",
        summary: "Code graph overview",
        counts: { nodes: 100205, edges: 212738, files: 20 },
        index_state: {
          queued: 1,
          cross_file_edges: 5,
          cross_file_ready: false,
        },
        scc_count: 2,
        largest_scc: 10,
        component_count: 3,
        top_pagerank: [],
        top_betweenness: [],
        file_centrality: { top_pagerank: [], top_betweenness: [] },
        community_count: 2,
        dead_code_count: 1,
        partial: true,
        communities: [],
        execution_flows: [],
        dead_code: [],
        entry_points: ["src/main.rs"],
        api_contract_files: [],
      }),
    );

    openToolCard();
    expect(screen.getByTestId("analysis-report")).toBeInTheDocument();
    expect(screen.getAllByText("Nodes").length).toBeGreaterThan(0);
    expect(screen.getAllByText("100205").length).toBeGreaterThan(0);
    expect(screen.getAllByText("queued 1").length).toBeGreaterThan(0);
  });

  it("renders non-JSON engine errors without crashing", () => {
    renderToolContent("dead_code", "engine unavailable");

    openToolCard();
    expect(screen.queryByTestId("analysis-report")).not.toBeInTheDocument();
    expect(screen.getByText("engine unavailable")).toBeInTheDocument();
  });

  it("expands a long section on demand", () => {
    const rows = Array.from({ length: 15 }, (_, index) => ({
      path: `src/a${index}.ts`,
      biomarker: `entry-${index}`,
      category: "dry",
      dimension: "maintainability",
      severity: "Low",
      line: index + 1,
      detail: `value-${index}`,
    }));
    renderToolContent(
      "code_duplication",
      JSON.stringify({
        tool: "code_duplication",
        summary: "Duplication",
        aggregate: {
          file_count: 15,
          clone_pair_count: 0,
          duplication_pct: 0,
          duplication_percent: 0,
        },
        clones: [],
        dry_violations: rows,
        test_smells: [],
      }),
    );

    openToolCard();
    expect(screen.queryByText("entry-14")).not.toBeInTheDocument();

    fireEvent.click(
      screen.getByRole("button", { name: "Show 3 more in DRY violations" }),
    );
    expect(screen.getByText("entry-14")).toBeInTheDocument();
  });

  it("routes plain-text agent_finish results through FinalReportView legacy fallback", () => {
    renderToolContent("agent_finish", "Plain legacy report");

    expect(screen.queryByTestId("generic-tool")).not.toBeInTheDocument();
    expect(screen.queryByTestId("final-report-view")).not.toBeInTheDocument();
    expect(screen.getByTestId("final-report-tool")).toBeInTheDocument();
    openToolCard();
    expect(
      screen.getByText("Plain legacy report", { selector: "p" }),
    ).toBeInTheDocument();
  });

  it("routes service-mode integration output with exec metadata to ExecToolCard", () => {
    renderToolContent(
      "service_dev_server",
      "stdout:\nready\nstderr:\n<empty>\n",
      {
        args: { command: "npm run dev" },
        extra: {
          process_id: "exec_service_dev",
          status: "running",
          short_description: "Dev server",
          command: "npm run dev",
          mode: "service",
          cwd: "/workspace",
        },
      },
    );

    expect(screen.queryByTestId("generic-tool")).not.toBeInTheDocument();
    expect(screen.getByTestId("exec-tool-exec")).toBeInTheDocument();
    expect(screen.getByText("Dev server")).toBeInTheDocument();
    openToolCard();
    expect(screen.getByText("exec_service_dev")).toBeInTheDocument();
  });

  it("renders valid enrichment on generic tools without changing the raw fallback", () => {
    renderToolContent("unknown_tool", "raw legacy fallback", {
      enrichment: {
        schema_version: 1,
        references: [
          {
            kind: "path",
            target: "src/lib.rs",
            label: "lib.rs",
            provenance: "native",
            line1: 2,
            line2: 4,
            status: "updated",
          },
        ],
      },
    });

    openToolCard();
    expect(screen.getByTestId("tool-enrichment")).toBeInTheDocument();
    expect(screen.getByText("path: lib.rs:2-4 (updated)")).toBeInTheDocument();
    expect(screen.getByText("raw legacy fallback")).toBeInTheDocument();
  });

  it("ignores unknown enrichment versions and kinds safely", () => {
    renderToolContent("unknown_tool", "raw legacy fallback", {
      enrichment: {
        schema_version: 2,
        references: [
          {
            kind: "path",
            target: "src/lib.rs",
            provenance: "native",
          },
        ],
      } as unknown as ToolEnrichment,
    });

    openToolCard();
    expect(screen.queryByTestId("tool-enrichment")).not.toBeInTheDocument();
    expect(screen.getByText("raw legacy fallback")).toBeInTheDocument();
  });

  it("keeps specialized cards ahead of generic enrichment rendering", () => {
    renderToolContent("process_start", "Process started", {
      enrichment: {
        schema_version: 1,
        references: [
          {
            kind: "process",
            target: "process-1",
            provenance: "native",
          },
        ],
      },
    });

    expect(screen.getByTestId("exec-tool-process_start")).toBeInTheDocument();
    expect(screen.queryByTestId("generic-tool")).not.toBeInTheDocument();
    expect(screen.queryByTestId("tool-enrichment")).not.toBeInTheDocument();
  });

  it("renders tool results from an explicit non-current thread", () => {
    const id = "call-agent-finish-thread-b";
    const chat = createDefaultChatState();
    const currentId = chat.current_thread_id;
    const currentRuntime = chat.threads[currentId];
    const otherRuntime = {
      ...currentRuntime,
      thread: {
        ...currentRuntime.thread,
        id: "thread-b",
        messages: [makeToolMessage(id, "Right thread report")] as ChatMessages,
      },
    };
    currentRuntime.thread.messages = [
      makeToolMessage(id, "Wrong current report"),
    ] as ChatMessages;
    chat.threads["thread-b"] = otherRuntime;
    chat.open_thread_ids = [currentId, "thread-b"];

    render(
      <ToolContent
        toolCalls={[makeToolCall("agent_finish", id)]}
        threadId="thread-b"
      />,
      { preloadedState: { chat } },
    );

    openToolCard();
    expect(
      screen.getByText("Right thread report", { selector: "p" }),
    ).toBeInTheDocument();
    expect(screen.queryByText("Wrong current report")).not.toBeInTheDocument();
  });

  it("agent_finish renders one TranscriptItem row with Report verb and summary target", () => {
    const { container } = renderToolContent(
      "agent_finish",
      STRUCTURED_FINAL_REPORT,
    );
    const items = container.querySelectorAll("[data-transcript-item]");
    expect(items).toHaveLength(1);
    expect(items[0]).toHaveAttribute("data-testid", "final-report-tool");
    expect(screen.getByTestId("transcript-verb")).toHaveTextContent("Report");
    expect(screen.getByTestId("transcript-target")).toHaveTextContent(
      "Added routing tests.",
    );
    expect(screen.getByTestId("transcript-meta")).toHaveTextContent(
      "1/1 checks reported passed",
    );
    expect(screen.queryByTestId("transcript-status-pill")).toBeNull();
    expect(container.textContent).not.toContain("Technical details");
    expect(container.querySelector("[data-density]")).toBeNull();
  });

  it("agent_finish reported failure shows a failed pill", () => {
    const { container } = renderToolContent(
      "agent_finish",
      structuredFinalReport(false),
    );
    expect(container.querySelector("section")).toHaveAttribute(
      "data-status",
      "failed",
    );
    expect(screen.getByTestId("transcript-status-pill")).toHaveTextContent(
      "Reported failure",
    );
  });
});

const DEDICATED_COMPACT_NAMES = [
  ...DEDICATED_TOOL_CARD_NAMES.filter((name) => name !== "task_done"),
  "ask_questions",
  "ask",
  "sleep",
];

describe("compact dedicated transcript composition", () => {
  it.each(DEDICATED_COMPACT_NAMES)(
    "%s and aliases never fall through to generic and begin open only for unanswered questions",
    (name) => {
      const pascal = name
        .split("_")
        .map((part) => part[0].toUpperCase() + part.slice(1))
        .join("");
      for (const alias of [name, `t_${name}`, pascal]) {
        for (const missing of [true, false]) {
          const { container, unmount } = renderToolContent(
            alias,
            "RAW_TECHNICAL_SENTINEL: not recognized",
            {
              missing,
              args: {
                task: "Inspect the scoped change",
                slug: "main-plan",
                description: "Wait for evidence",
                duration_ms: 1000,
              },
            },
          );
          expect(screen.queryByTestId("generic-tool"), alias).toBeNull();
          if (name === "ask_questions" || name === "ask") {
            expect(
              screen.getByTestId("ask-questions-tool"),
              alias,
            ).toBeInTheDocument();
            unmount();
            continue;
          }
          const row = container.querySelector("section[data-transcript-item]");
          expect(row, alias).not.toBeNull();
          expect(row).toHaveAttribute("data-open", "false");
          expect(row?.querySelector("button")).not.toHaveTextContent(
            "RAW_TECHNICAL_SENTINEL",
          );
          expect(row?.querySelector("button[aria-expanded]")).toHaveAttribute(
            "aria-expanded",
            "false",
          );
          unmount();
        }
      }
    },
  );

  it.each([
    ["doc_get", "unknown"],
    ["doc_list", "unknown"],
    ["agent_finish", "unknown"],
    ["subagent", "unknown"],
  ])(
    "%s missing historical output is %s, not success or running",
    (name, status) => {
      const { container } = renderToolContent(name, "", { missing: true });
      expect(container.querySelector("section")).toHaveAttribute(
        "data-status",
        status,
      );
      expect(screen.queryByTestId("generic-tool")).toBeNull();
      expect(container.querySelector(".lucide-loader-circle")).toBeNull();
      expect(container.querySelector("button")).toHaveAttribute(
        "aria-expanded",
        "false",
      );
    },
  );

  it("a genuinely busy legacy launch can show request activity without inventing child state", () => {
    const { container } = renderToolContent("subagent", "", {
      missing: true,
      busy: true,
      args: { task: "Inspect the scoped change" },
    });
    expect(container.querySelector("section")).toHaveAttribute(
      "data-status",
      "running",
    );
    expect(screen.getByTestId("transcript-status-pill")).toHaveTextContent(
      "Running",
    );
    expect(screen.getByTestId("transcript-row")).not.toHaveTextContent(
      /queued|completed|verified/iu,
    );
  });

  it.each([
    undefined,
    "future_state",
    "queued",
    "running",
    "waiting_for_approval",
    "completed",
    "failed",
  ])(
    "launch status %s is evidence-limited and raw output is only deeper",
    (status) => {
      const { container } = renderToolContent(
        "subagent",
        "RAW_LAUNCH_ONLY_ONCE",
        {
          args: { task: "Inspect scoped files" },
          resultExtra: {
            background_agent_id: "bg-child",
            child_chat_id: "child-chat",
            ...(status ? { background_agent_status: status } : {}),
          },
        },
      );
      const row = screen.getByTestId("background-agent-inline");
      const outer = within(row).getByTestId("transcript-toggle");
      expect(outer).toHaveAttribute(
        "aria-expanded",
        status === "waiting_for_approval" ? "true" : "false",
      );
      expect(within(row).getByTestId("transcript-target")).toHaveTextContent(
        "Inspect scoped files",
      );
      const expected =
        !status || status === "future_state"
          ? "Unknown"
          : status === "waiting_for_approval"
            ? "Approval needed"
            : status === "completed"
              ? null
              : status[0].toUpperCase() + status.slice(1);
      if (expected) {
        expect(
          within(row).getByTestId("transcript-status-pill"),
        ).toHaveTextContent(expected);
      } else {
        expect(within(row).queryByTestId("transcript-status-pill")).toBeNull();
      }
      expect(within(row).getByTestId("transcript-row")).not.toHaveTextContent(
        "RAW_LAUNCH_ONLY_ONCE",
      );
      expect(
        container.querySelectorAll('[data-transcript-item="true"]'),
      ).toHaveLength(1);
      if (status !== "waiting_for_approval") fireEvent.click(outer);
      fireEvent.click(within(row).getByRole("button", { name: /^Raw/ }));
      expect(within(row).getByTestId("transcript-raw")).toHaveTextContent(
        "RAW_LAUNCH_ONLY_ONCE",
      );
      expect(container.querySelector("button button")).toBeNull();
    },
  );

  it.each([false, true])(
    "failed launch keeps request failure separate from child state with subscribed=%s",
    (subscribed) => {
      const child = {
        agent_id: "bg-child",
        parent_chat_id: "parent",
        child_chat_id: "child-chat",
        kind: "subagent",
        status: "running",
        title: "Live work",
        progress: "Reading files",
        step_count: 1,
        last_activity: null,
        target_files: [],
        edited_files: [],
        diff_summary: null,
        conflict_summary: null,
        result_summary: null,
        error: null,
        started_at: null,
        finished_at: null,
        change_seq: 1,
      } satisfies BackgroundAgentSummary;
      const { store } = renderToolContent(
        "subagent",
        "Request transport failed",
        {
          failed: true,
          resultExtra: {
            background_agent_id: "bg-child",
            child_chat_id: "child-chat",
            background_agent_status: "running",
          },
          backgroundAgents: subscribed ? { "bg-child": child } : {},
        },
      );
      const row = screen.getByTestId("background-agent-inline");
      expect(row).toHaveAttribute("data-status", "failed");
      expect(
        within(row).getByTestId("transcript-status-pill"),
      ).toHaveTextContent("Request failed");
      fireEvent.click(within(row).getByTestId("transcript-toggle"));
      fireEvent.click(within(row).getByRole("button", { name: /^Raw/ }));
      expect(within(row).getByTestId("transcript-raw")).toHaveTextContent(
        "Request transport failed",
      );
      fireEvent.click(screen.getByRole("button", { name: "Open trajectory" }));
      expect(selectCurrentThreadId(store.getState())).toBe("child-chat");
      expect(child.status).toBe("running");
    },
  );

  it("preview remains a single preview row and cannot become a live launch card", () => {
    const chat = createDefaultChatState();
    const receipt = launchPreviewReceipt();
    const call = {
      ...launchPreviewCall,
      function: {
        ...launchPreviewCall.function,
        arguments: JSON.stringify({
          action: "preview",
          task: `Inspect accepted context ${"x".repeat(9000)}ARGUMENT_TAIL`,
        }),
      },
    };
    receipt.content = `${"x".repeat(9000)}RESPONSE_TAIL`;
    receipt.extra = {
      ...receipt.extra,
      diagnostic: `${"x".repeat(9000)}METADATA_TAIL`,
    };
    chat.threads[chat.current_thread_id].thread.messages = [receipt];
    const { container } = render(<ToolContent toolCalls={[call]} />, {
      preloadedState: { chat },
    });
    const item = screen.getByTestId("launch-preview");
    expect(
      container.querySelectorAll("section[data-transcript-item]"),
    ).toHaveLength(1);
    expect(screen.queryByTestId("background-agent-inline")).toBeNull();
    expect(item).toHaveAttribute("data-open", "true");
    expect(
      within(item).getByTestId("transcript-status-pill"),
    ).toHaveTextContent("Blocked");
    expect(within(item).getByTestId("launch-blocked")).toHaveTextContent(
      "Launch blocked: 1 unresolved context entry",
    );
    expect(within(item).getByTestId("transcript-title")).not.toHaveTextContent(
      "ARGUMENT_TAIL",
    );
    expect(item).not.toHaveTextContent("RESPONSE_TAIL");
    expect(item).not.toHaveTextContent("METADATA_TAIL");
    fireEvent.click(within(item).getByRole("button", { name: "Raw" }));
    const raw = within(item).getByTestId("transcript-raw");
    for (const marker of ["ARGUMENT_TAIL", "RESPONSE_TAIL", "METADATA_TAIL"]) {
      expect(raw).toHaveTextContent(marker);
    }
    expect(container.querySelector("button button")).toBeNull();
    expect(
      screen.queryByRole("button", {
        name: /^(?:launch|approve|run request)$/i,
      }),
    ).toBeNull();
  });

  it("protocol-v2 decisions stay expanded, preserving endpoint, instance and explicit submit", async () => {
    localStorage.clear();
    const fetchMock = vi.fn().mockResolvedValue({ ok: true });
    vi.stubGlobal("fetch", fetchMock);
    try {
      const { user, container } = renderToolContent("ask_questions", "", {
        missing: true,
        pendingQuestions: [
          {
            tool_call_id: "call-ask-questions",
            asked_at_ms: 42,
            status: "pending",
            response_protocol_version: 2,
            questions: [
              { id: "one", type: "yes_no", text: "Proceed with the change?" },
            ],
          },
        ],
      });
      const card = container.querySelector("section");
      expect(card).toHaveTextContent("Needs you");
      expect(card).toHaveAttribute("data-open", "true");
      await user.click(screen.getByRole("radio", { name: "No" }));
      expect(fetchMock).not.toHaveBeenCalled();
      expect(container.querySelector("button button")).toBeNull();
      await user.click(screen.getByRole("button", { name: "Submit response" }));
      expect(fetchMock).toHaveBeenCalledOnce();
      const [url, request] = fetchMock.mock.calls[0] as [string, RequestInit];
      expect(url).toMatch(/\/v1\/chats\/[^/]+\/commands$/u);
      expect(JSON.parse(String(request.body))).toMatchObject({
        type: "submit_question_response",
        tool_call_id: "call-ask-questions",
        asked_at_ms: 42,
        response: {
          answers: [{ id: "one", disposition: "answered", answer: false }],
        },
      });
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it.each(["{broken", '{"success":true}', "Completed and verified!"])(
    "unknown final report %s stays neutral",
    (content) => {
      const { container } = renderToolContent("agent_finish", content);
      expect(container.querySelector(".lucide-circle-check")).toBeNull();
      expect(container.querySelector("section")).toHaveAttribute(
        "data-status",
        "unknown",
      );
      expect(screen.getByTestId("transcript-status-pill")).toHaveTextContent(
        "Outcome unconfirmed",
      );
    },
  );

  it("final report disclosure keeps three facts and complete raw arguments, response and metadata", () => {
    const report = `${STRUCTURED_FINAL_REPORT.slice(
      0,
      -1,
    )},"extra":"${"x".repeat(9000)}REPORT_TAIL"}`;
    const { container } = renderToolContent("agent_finish", report, {
      args: {
        success: true,
        report: `Original report argument ${"x".repeat(9000)}ARGUMENT_TAIL`,
      },
      resultExtra: {
        diagnostic: `Receipt metadata ${"x".repeat(9000)}METADATA_TAIL`,
      },
    });
    openToolCard();
    const summary = container.querySelector('[data-section="summary"]');
    expect(summary?.querySelectorAll("dt")).toHaveLength(3);
    expect(screen.getByTestId("final-report-view")).toHaveTextContent(
      "npm run test -- ToolsContent --run",
    );
    fireEvent.click(screen.getByRole("button", { name: /^Raw/ }));
    const raw = screen.getByTestId("transcript-raw");
    expect(raw).toHaveTextContent("ARGUMENT_TAIL");
    expect(raw).toHaveTextContent("REPORT_TAIL");
    expect(raw).toHaveTextContent("METADATA_TAIL");
    expect(container.textContent).not.toContain("Technical details");
    expect(container.querySelector("button button")).toBeNull();
  });

  it("final report result updates never force its explicit closed choice open", () => {
    const { store, container } = renderToolContent("agent_finish", "", {
      missing: true,
    });
    const outer = screen.getByRole("button", { expanded: false });
    const threadId = selectCurrentThreadId(store.getState());
    act(() => {
      store.dispatch(
        applyChatEvent({
          type: "message_added",
          chat_id: threadId,
          seq: "1",
          index: 0,
          message: {
            ...makeToolMessage(
              "call-agent-finish",
              structuredFinalReport(false),
            ),
            message_id: "report-result",
          },
        }),
      );
    });
    expect(outer).toHaveAttribute("aria-expanded", "false");
    expect(container.querySelector("section")).toHaveAttribute(
      "data-status",
      "failed",
    );
  });
});

describe("neutral dedicated outcome regressions", () => {
  it.each(["task_done"])(
    "%s unknown results and idle missing results never imply success",
    (name) => {
      for (const missing of [false, true]) {
        const { container, unmount } = renderToolContent(
          name,
          "unverified prose",
          { missing },
        );
        expect(container.querySelector("section")).toHaveAttribute(
          "data-status",
          missing ? "unknown" : "done",
        );
        expect(container.querySelector(".lucide-circle-check")).toBeNull();
        expect(container.querySelector(".lucide-loader-circle")).toBeNull();
        if (name === "task_done") {
          if (!missing) {
            expect(screen.getByTestId("transcript-meta")).toHaveTextContent(
              "No verification evidence",
            );
          }
          if (missing) {
            expect(
              screen.getByTestId("transcript-status-pill"),
            ).toHaveTextContent("No result");
          }
          expect(
            container.querySelector('[data-density="compact"]'),
          ).toBeNull();
        }
        unmount();
      }
    },
  );

  it.each([
    ["task_done", true, "running"],
    ["agent_finish", true, "running"],
    ["agent_finish", false, "unknown"],
  ] as const)(
    "%s absent result with busy=%s stays %s without promoting an outcome",
    (name, busy, status) => {
      const { container } = renderToolContent(name, "", {
        missing: true,
        busy,
      });
      expect(container.querySelector("section")).toHaveAttribute(
        "data-status",
        status,
      );
      const indicator = within(
        screen.getByTestId("transcript-icon"),
      ).queryByTestId("logo-animation");
      if (busy)
        expect(indicator).toHaveAttribute(
          "data-variant",
          expect.stringMatching(/^[a-z]+$/u),
        );
      else expect(indicator).toBeNull();
      expect(container.querySelector(".lucide-circle-check")).toBeNull();
      expect(screen.queryByTestId("generic-tool")).toBeNull();
      expect(container.querySelector("button")).toHaveAttribute(
        "aria-expanded",
        "false",
      );
      if (name === "agent_finish") {
        expect(screen.getByTestId("transcript-status-pill")).toHaveTextContent(
          busy ? "Running" : "No result",
        );
        expect(screen.getByRole("button")).not.toHaveTextContent(
          /queued|completed|verified|success/iu,
        );
      }
    },
  );

  it("agent_finish retains non-string multimodal history in raw, never generic", () => {
    const content = [
      { m_type: "text", m_content: "Original multimodal report" },
      { m_type: "image/png", m_content: "abc123" },
    ];
    const id = "non-string-report";
    const chat = createDefaultChatState();
    chat.threads[chat.current_thread_id].thread.messages = [
      { role: "tool", tool_call_id: id, content, tool_failed: false },
    ];
    render(<ToolContent toolCalls={[makeToolCall("agent_finish", id)]} />, {
      preloadedState: { chat },
    });
    expect(screen.queryByTestId("generic-tool")).toBeNull();
    expect(screen.getByTestId("final-report-tool")).toBeInTheDocument();
    expect(screen.getByTestId("transcript-status-pill")).toHaveTextContent(
      "Outcome unconfirmed",
    );
    openToolCard();
    fireEvent.click(screen.getByRole("button", { name: /^Raw/ }));
    expect(screen.getByTestId("transcript-raw")).toHaveTextContent(
      "Original multimodal report",
    );
  });
});

describe("multimodal tool images", () => {
  it("renders real image parts and skips omitted placeholders", () => {
    const id = "mm-omitted";
    const chat = createDefaultChatState();
    chat.threads[chat.current_thread_id].thread.messages = [
      {
        role: "tool",
        tool_call_id: id,
        content: [
          { m_type: "text", m_content: "captured" },
          { m_type: "image/png", m_content: "<omitted>" },
          { m_type: "image/png", m_content: "iVBORw0KGgo=" },
        ],
        tool_failed: false,
      },
    ];
    const { container } = render(
      <ToolContent toolCalls={[makeToolCall("screenshot", id)]} />,
      { preloadedState: { chat } },
    );
    const sources = Array.from(container.querySelectorAll("img")).map(
      (image) => image.getAttribute("src") ?? "",
    );
    expect(sources).toEqual(["data:image/png;base64,iVBORw0KGgo="]);
  });
});

describe("removed review tool history", () => {
  it.each(["code_review", "review", "t_review"])(
    "%s historical messages fall back to the generic renderer",
    (name) => {
      const { container } = renderToolContent(name, "Original review receipt", {
        resultExtra: {
          review_report: { outcome: "inconclusive", findings: [] },
        },
      });
      expect(screen.getByTestId("generic-tool")).toBeInTheDocument();
      expect(container.textContent).not.toContain("Review unavailable");
    },
  );
});

describe("removed semantic search tool history", () => {
  it.each(["search_semantic", "t_search_semantic", "t_semantic_search"])(
    "%s historical messages fall back to the generic renderer",
    (name) => {
      renderToolContent(name, "performed search, results below", {
        args: { queries: "frog", scope: "workspace" },
      });
      expect(screen.getByTestId("generic-tool")).toBeInTheDocument();
    },
  );
});

describe("App family routing", () => {
  it("routes all ten families and t aliases before generic fallback", () => {
    for (const name of [
      "app",
      "app_build",
      "app_state",
      "app_binding",
      "app_layout",
      "app_view",
      "app_source",
      "app_event",
      "app_inspect",
      "app_screenshot",
    ]) {
      for (const alias of [name, `t_${name}`]) {
        const { unmount } = renderToolContent(alias, '{"revision":"r"}', {
          args: { action: "get" },
        });
        expect(screen.getByTestId("app-tool")).toBeInTheDocument();
        expect(screen.queryByTestId("generic-tool")).toBeNull();
        unmount();
      }
    }
  });
  it("keeps App multimodal capture in its specialized card and missing results neutral", () => {
    const id = "app-png";
    const chat = createDefaultChatState();
    chat.threads[chat.current_thread_id].thread.messages = [
      {
        role: "tool",
        tool_call_id: id,
        content: [
          {
            m_type: "text",
            m_content: '{"revision":"r","trust":"app_reported"}',
          },
          { m_type: "image/png", m_content: "iVBORw0KGgo=" },
        ],
        tool_failed: false,
      },
    ];
    const { unmount } = render(
      <ToolContent
        toolCalls={[
          makeToolCall("t_app_screenshot", id, { action: "capture" }),
        ]}
      />,
      { preloadedState: { chat } },
    );
    expect(screen.getByTestId("app-tool")).toBeInTheDocument();
    expect(screen.queryByTestId("multimodal-tool")).toBeNull();
    openToolCard();
    expect(
      screen.getByTestId("app-tool-images").querySelector("img"),
    ).toHaveAttribute("src", "data:image/png;base64,iVBORw0KGgo=");
    unmount();
    renderToolContent("app", "", { missing: true });
    expect(screen.getByTestId("transcript-status-pill")).toHaveTextContent(
      "No result",
    );
  });
  it("shows Pending only for the owning active call", () => {
    renderToolContent("app", "", { missing: true, busy: true });
    expect(screen.getByTestId("transcript-status-pill")).toHaveTextContent(
      "Pending",
    );
  });
});

describe("subagent launch assignment", () => {
  const LAUNCH_CALL_ID = "call-subagent-launch";
  const LAUNCH_BRIEF =
    "Audit **ToolsContent** launch routing\n\nKeep the status card intact.";
  const LAUNCH_RECEIPT = [
    "✓ Accepted background subagent: Audit **ToolsContent** launch routing",
    "- agent_id: bgagent-launch",
    "- status: queued",
    "- child_chat_id: subchat-launch",
    "- model: local/receipt-model",
    "",
    "Open the child trajectory: [view](refact://chat/subchat-launch)",
    "",
    "The completion will be pushed back into this chat automatically.",
  ].join("\n");

  function acceptedLaunchExtra(parentChatId: string): Record<string, unknown> {
    return {
      background_agent_id: "bgagent-launch",
      background_agent_kind: "subagent",
      background_agent_status: "queued",
      child_chat_id: "subchat-launch",
      launch_revision: 3,
      launch_digest: "launch-digest",
      model: "local/receipt-model",
      model_type: "default",
      worktree_branch: null,
      auto_merge: null,
      background_agent_parent_chat_id: parentChatId,
      tool_output: {
        agent_id: "bgagent-launch",
        child_chat_id: "subchat-launch",
        status: "queued",
        model: "local/receipt-model",
      },
    };
  }

  function withoutKey(
    extra: Record<string, unknown>,
    key: string,
  ): Record<string, unknown> {
    return Object.fromEntries(
      Object.entries(extra).filter(([name]) => name !== key),
    );
  }

  type LaunchFixture = {
    toolName?: string;
    args?: Record<string, unknown>;
    extra?: (parentChatId: string) => Record<string, unknown>;
    failed?: boolean;
    missing?: boolean;
    busy?: boolean;
  };

  function renderLaunch(fixture: LaunchFixture = {}) {
    const chat = createDefaultChatState();
    const parentChatId = chat.current_thread_id;
    const runtime = chat.threads[parentChatId];
    runtime.streaming = fixture.busy === true;
    runtime.waiting_for_response = false;
    const call = makeToolCall(
      fixture.toolName ?? "subagent",
      LAUNCH_CALL_ID,
      fixture.args ?? { task: LAUNCH_BRIEF },
    );
    const receipt: ToolMessage = {
      role: "tool",
      tool_call_id: LAUNCH_CALL_ID,
      content: LAUNCH_RECEIPT,
      tool_failed: fixture.failed === true,
      extra: (fixture.extra ?? acceptedLaunchExtra)(parentChatId),
    };
    runtime.thread.messages = fixture.missing
      ? [{ role: "assistant", content: "", tool_calls: [call] }]
      : [receipt];
    const view = render(<ToolContent toolCalls={[call]} />, {
      preloadedState: { chat },
    });
    return { ...view, parentChatId };
  }

  function follows(first: Node, second: Node): boolean {
    return Boolean(
      first.compareDocumentPosition(second) & Node.DOCUMENT_POSITION_FOLLOWING,
    );
  }

  it("shows the accepted brief as one outgoing assignment ahead of the unchanged status card", () => {
    const { container, store, parentChatId } = renderLaunch({
      args: {
        task: LAUNCH_BRIEF,
        route: { from: "args-parent", to: "args-child" },
        from_alias: "ARGS_SENDER_ALIAS",
        to_alias: "ARGS_RECIPIENT_ALIAS",
        alias: "ARGS_ALIAS",
        status: "completed",
        child_chat_id: "args-child",
      },
    });
    const bubble = screen.getByRole("article", {
      name: `Assignment from chat ${parentChatId} to chat subchat-launch`,
    });
    expect(bubble).toHaveAttribute("data-direction", "outgoing");
    const sender = within(bubble).getByText(parentChatId);
    const arrow = within(bubble).getByLabelText("to");
    const recipient = within(bubble).getByText("subchat-launch");
    const label = within(bubble).getByText("Assignment");
    const emphasis = within(bubble).getByText("ToolsContent");
    expect(follows(sender, arrow)).toBe(true);
    expect(follows(arrow, recipient)).toBe(true);
    expect(follows(recipient, label)).toBe(true);
    expect(follows(label, emphasis)).toBe(true);
    expect(emphasis.tagName).toBe("STRONG");
    expect(bubble).toHaveTextContent("Audit ToolsContent launch routing");
    expect(bubble).toHaveTextContent("Keep the status card intact.");
    for (const echoed of [
      "Accepted background subagent",
      "bgagent-launch",
      "local/receipt-model",
      "launch-digest",
      "refact://chat",
      "args-",
      "ARGS_",
      /queued/iu,
      /completed/iu,
    ]) {
      expect(bubble).not.toHaveTextContent(echoed);
    }
    expect(within(bubble).queryAllByRole("button")).toHaveLength(0);
    expect(within(bubble).queryAllByRole("link")).toHaveLength(0);
    expect(container.querySelectorAll("[data-direction]")).toHaveLength(1);

    const cards = screen.getAllByTestId("background-agent-inline");
    expect(cards).toHaveLength(1);
    const card = cards[0];
    expect(follows(bubble, card)).toBe(true);
    expect(bubble.contains(card)).toBe(false);
    expect(
      container.querySelectorAll('[data-transcript-item="true"]'),
    ).toHaveLength(1);
    expect(card).toHaveAttribute("data-agent-kind", "subagent");
    expect(
      within(card).getByTestId("transcript-status-pill"),
    ).toHaveTextContent("Queued");
    expect(within(card).getByTestId("transcript-toggle")).toHaveAttribute(
      "aria-expanded",
      "false",
    );
    fireEvent.click(within(card).getByTestId("transcript-toggle"));
    expect(
      screen.getAllByRole("button", { name: "Open trajectory" }),
    ).toHaveLength(1);
    fireEvent.click(
      within(card).getByRole("button", { name: "Open trajectory" }),
    );
    expect(selectCurrentThreadId(store.getState())).toBe("subchat-launch");
  });

  it.each<[string, LaunchFixture, "card" | "preview" | "pending"]>([
    [
      "a successful preview carrying launch identity",
      {
        args: { action: "preview", task: LAUNCH_BRIEF },
        extra: (parent) => ({
          ...launchPreviewReceipt().extra,
          ...acceptedLaunchExtra(parent),
        }),
      },
      "preview",
    ],
    [
      "a run receipt flagged as a preview",
      {
        extra: (parent) => ({ ...acceptedLaunchExtra(parent), preview: true }),
      },
      "card",
    ],
    ["a failed result with identity metadata", { failed: true }, "card"],
    ["a missing output", { missing: true }, "pending"],
    ["a pending output", { missing: true, busy: true }, "pending"],
    [
      "a receipt still waiting for approval",
      {
        extra: (parent) => ({
          ...acceptedLaunchExtra(parent),
          background_agent_status: "waiting_for_approval",
        }),
      },
      "card",
    ],
    [
      "a receipt without a launch status",
      {
        extra: (parent) =>
          withoutKey(acceptedLaunchExtra(parent), "background_agent_status"),
      },
      "card",
    ],
    [
      "a parent that is not the active chat",
      { extra: () => acceptedLaunchExtra("other-parent-chat") },
      "card",
    ],
    [
      "a parent only in the legacy parent field",
      {
        extra: (parent) => ({
          ...withoutKey(
            acceptedLaunchExtra(parent),
            "background_agent_parent_chat_id",
          ),
          parent_chat_id: parent,
        }),
      },
      "card",
    ],
    [
      "a missing child chat",
      {
        extra: (parent) =>
          withoutKey(acceptedLaunchExtra(parent), "child_chat_id"),
      },
      "card",
    ],
    [
      "a child chat only in the call arguments",
      {
        args: { task: LAUNCH_BRIEF, child_chat_id: "subchat-launch" },
        extra: (parent) =>
          withoutKey(acceptedLaunchExtra(parent), "child_chat_id"),
      },
      "card",
    ],
    [
      "a blank child chat",
      {
        extra: (parent) => ({
          ...acceptedLaunchExtra(parent),
          child_chat_id: " \t",
        }),
      },
      "card",
    ],
    [
      "a non-string child chat",
      {
        extra: (parent) => ({
          ...acceptedLaunchExtra(parent),
          child_chat_id: 42,
        }),
      },
      "card",
    ],
    [
      "a child chat equal to the parent chat",
      {
        extra: (parent) => ({
          ...acceptedLaunchExtra(parent),
          child_chat_id: parent,
        }),
      },
      "card",
    ],
    [
      "a missing background agent id",
      {
        extra: (parent) =>
          withoutKey(acceptedLaunchExtra(parent), "background_agent_id"),
      },
      "pending",
    ],
    [
      "a receipt of another agent kind",
      {
        extra: (parent) => ({
          ...acceptedLaunchExtra(parent),
          background_agent_kind: "delegate",
        }),
      },
      "card",
    ],
    [
      "a legacy delegate without launch facts",
      {
        toolName: "delegate",
        extra: () => ({
          background_agent_id: "bgagent-launch",
          background_agent_kind: "delegate",
          child_chat_id: "subchat-launch",
        }),
      },
      "card",
    ],
    ["an empty brief", { args: { task: " \n\t" } }, "card"],
    ["a non-string brief", { args: { task: ["Audit"] } }, "card"],
  ])("shows no assignment for %s", (_name, fixture, presentation) => {
    const { container } = renderLaunch(fixture);
    expect(screen.queryByRole("article", { name: /^Assignment/u })).toBeNull();
    expect(container.querySelector("[data-direction]")).toBeNull();
    expect(screen.queryByText("Assignment")).toBeNull();
    expect(screen.queryAllByTestId("background-agent-inline")).toHaveLength(
      presentation === "card" ? 1 : 0,
    );
    expect(screen.queryAllByTestId("launch-preview")).toHaveLength(
      presentation === "preview" ? 1 : 0,
    );
    expect(
      container.querySelectorAll('[data-transcript-item="true"]'),
    ).toHaveLength(1);
  });
});
