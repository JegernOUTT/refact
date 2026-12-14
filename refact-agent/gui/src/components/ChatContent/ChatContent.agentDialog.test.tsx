import { describe, it, expect } from "vitest";
import { pythonCall } from "../../__tests__/pythonFixtures";
import { normalizeMessage } from "../../features/Chat/Thread/reducer";
import type {
  ChatMessages,
  PythonCallRecord,
  ToolCall,
  PythonRunExtra,
  EventMessage,
} from "../../services/refact/types";
import {
  createDefaultChatState,
  fireEvent,
  render,
  screen,
  within,
} from "../../utils/test-utils";
import { ChatContent } from "./ChatContent";
import {
  buildDisplayItems,
  tryIncrementalDisplayItemsUpdate,
} from "./ChatContentDisplayItems";
import { groupToolRuns } from "./toolRunGroups";
import { indexResults } from "./ArchivedResults";
import { destinations, trajectoryIndex } from "./trajectoryIndex";
import type { AgentRoute } from "./AgentDialog/agentRoute";
import { agentDialogGalleryCases } from "./AgentDialog/agentDialogGallery.fixtures";
import dialogStyles from "./AgentDialog/AgentDialog.module.css";
import { resumeReceipt } from "../Tools/AgenticTool/resumeFixtures";

const parent = { chat_id: "chat-parent", alias: "fern-27" };
const child = {
  chat_id: "subchat-child",
  agent_id: "bgagent-1",
  alias: "otter-41",
};
const brief = { kind: "subagent_brief", from: parent, to: child };
const question = {
  kind: "subagent_question",
  from: child,
  to: parent,
  question_id: "q-1",
};
const answer = {
  kind: "agent_answer",
  from: parent,
  to: child,
  question_id: "q-1",
};
const result = {
  kind: "subagent_finished",
  from: child,
  to: parent,
  status: "completed",
};
const assignment = "Check the palette.";
const prompt = "Which swatch should I use?";
const reply = "Use the cobalt swatch.";
const summary = "Cobalt confirmed in the palette.";

function receipt(kind: string, route: AgentRoute, outcome = "queued") {
  return {
    kind,
    route,
    to: route.to,
    delivery_id: `delivery-${kind}`,
    outcome,
    accepted: true,
  };
}

function native(
  seq: number,
  name: string,
  args: Record<string, unknown>,
  extra: Record<string, unknown>,
  content = "Stored response",
) {
  const call_id = `py_run_${seq}`;
  return {
    ...pythonCall,
    seq,
    call_id,
    tool: name,
    status: "ok" as const,
    args_preview: "{}",
    native: {
      tool_call_id: call_id,
      name,
      arguments: JSON.stringify(args),
      content,
      extra,
      tool_failed: false,
    },
  };
}

function call(
  name: string,
  id: string,
  args: Record<string, unknown> = {},
): ToolCall {
  return {
    id,
    index: 0,
    type: "function",
    function: { name, arguments: JSON.stringify(args) },
  };
}

function tools(
  name: string,
  id: string,
  args: Record<string, unknown>,
  content: string,
  fields: Record<string, unknown> = {},
): ChatMessages {
  const tool = { role: "tool" as const, tool_call_id: id, content, ...fields };
  return [
    {
      role: "assistant",
      message_id: id,
      content: "",
      tool_calls: [call(name, id, args)],
    },
    normalizeMessage(tool),
  ];
}

function script(
  id: string,
  calls: PythonCallRecord[],
  fields: Record<string, unknown> = {},
): ChatMessages {
  const python: PythonRunExtra = {
    schema: 1,
    run_id: id,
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
  return tools(
    "python",
    id,
    { code: "print('Do not infer the body from the script')" },
    "Do not infer the body from output",
    { python, ...fields },
  );
}

function event(
  source: string,
  content: string,
  route?: AgentRoute,
  payload: Record<string, unknown> = {},
): EventMessage {
  const metadata = { source, subkind: "system_notice", payload };
  const row = {
    role: "event" as const,
    content,
    ...metadata,
    event: metadata,
    route,
  };
  return row;
}

const launch = native(
  1,
  "subagent",
  { task: assignment },
  {
    background_agent_id: child.agent_id,
    background_agent_kind: "subagent",
    background_agent_status: "queued",
    child_chat_id: child.chat_id,
    background_agent_parent_chat_id: parent.chat_id,
    delivery_receipt: {
      ...receipt("subagent", brief),
      call_id: "py_run_1",
      seq: 1,
    },
  },
);
const ask = native(
  2,
  "agent_message",
  { to: "parent", text: prompt, expects_reply: true },
  {
    delivery_receipt: {
      ...receipt("agent_message", question),
      call_id: "py_run_2",
      seq: 2,
      question_id: "q-1",
    },
  },
);
const respond = native(
  3,
  "agent_message",
  { to: child.agent_id, text: reply, reply_to: "q-1" },
  {
    delivery_receipt: {
      ...receipt("agent_message", answer),
      call_id: "py_run_3",
      seq: 3,
    },
  },
);
const asked = event(
  "agents.notice",
  `[subagent question] agent ${child.agent_id} (${child.alias}, chat_id ${child.chat_id}) asks: ${prompt} — answer with agent_message(to="${child.agent_id}", reply_to="q-1", text=...)`,
  question,
);
const answered = event(
  "agents.message",
  `[message from parent ${parent.alias} · chat_id ${parent.chat_id}]\nAnswer to q-1: ${reply}`,
  answer,
  { from: "parent" },
);
const finished = event(
  "agents.spawn",
  `[background subagent finished]\nagent_id: ${child.agent_id}\nsmall_name: ${child.alias}\nstatus: completed\n\nSummary:\n${summary}\n\n(call agent_result(agent_id="bgagent-1") for details)`,
  result,
  {
    agent_id: child.agent_id,
    parent_chat_id: parent.chat_id,
    child_chat_id: child.chat_id,
    status: "completed",
    parent_tool_call_id: "launch",
  },
);
const terminal = {
  role: "assistant" as const,
  message_id: "terminal",
  content: summary,
  finish_reason: "stop" as const,
  delivery_receipt: receipt("subagent_finished", result, "recorded"),
};
const done = {
  role: "assistant" as const,
  content: "Next step.",
  message_id: "done",
};

function mount(messages: ChatMessages, chatId = parent.chat_id) {
  const chat = createDefaultChatState();
  const runtime = chat.threads[chat.current_thread_id];
  runtime.thread.id = chatId;
  runtime.thread.messages = messages;
  runtime.streaming = false;
  runtime.waiting_for_response = false;
  chat.current_thread_id = chatId;
  chat.open_thread_ids = [chatId];
  chat.threads = { [chatId]: runtime };
  return render(<ChatContent onStopStreaming={() => undefined} />, {
    preloadedState: {
      chat,
      config: { host: "vscode", lspPort: 8001, themeProps: {} },
    },
  });
}

describe("ChatContent agent exchanges", () => {
  it.each(["failed", "waiting_for_approval", "completed"] as const)(
    "indexes a validated child launch with current status %s",
    (status) => {
      const messages = script("launch", [launch]);
      const { entries } = trajectoryIndex(
        buildDisplayItems(messages, false),
        parent.chat_id,
        indexResults(messages),
        {
          agents: {
            [child.agent_id]: {
              agent_id: child.agent_id,
              parent_chat_id: parent.chat_id,
              child_chat_id: child.chat_id,
              kind: "subagent",
              status,
              title: assignment,
              progress: null,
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
            },
          },
        },
      );
      const agents = destinations(entries, "agents", assignment);
      expect(agents).toHaveLength(1);
      expect(agents[0].location.nested?.id).toBe(launch.call_id);
      expect(destinations(entries, "issues", "")).toEqual(
        status === "completed" ? [] : agents,
      );
    },
  );
  it("keeps a validated Python child launch reachable when long work is folded", async () => {
    const context = Array.from({ length: 71 }, (_, index) => ({
      ...event("context", `Notice ${index}`),
      message_id: `notice-${index}`,
    }));
    mount([
      ...context,
      ...script("launch", [launch]),
      event("context", "Next notice"),
      done,
    ]);
    expect(
      screen.queryByRole("article", { name: /Assignment from/u }),
    ).toBeNull();
    fireEvent.click(await screen.findByTestId("tool-run-toggle"));
    const article = await screen.findByRole("article", {
      name: `Assignment from ${parent.alias} to ${child.alias}`,
    });
    expect(article).toHaveTextContent(assignment);
    const scriptRow = screen.getByTestId("script-card");
    expect(scriptRow.nextElementSibling).toContainElement(article);
    expect(screen.getByTestId("tool-run-members")).toContainElement(article);
    expect(screen.queryByTestId("background-agent-inline")).toBeNull();
    const scriptCard = within(screen.getByTestId("script-card"));
    fireEvent.click(scriptCard.getByTestId("transcript-toggle"));
    expect(scriptCard.getByTestId("background-agent-inline")).toBeVisible();
    expect(
      screen.getByRole("article", { name: /Assignment from/u }),
    ).toHaveTextContent(assignment);
  });
  it.each([false, true])(
    "renders the four matching exchanges once, in order, in the child=%s transcript",
    async (isChild) => {
      const messages: ChatMessages = isChild
        ? [
            event("agents.spawn", assignment, brief, {
              config_name: "default",
            }),
            ...script("ask", [ask]),
            answered,
            terminal,
          ]
        : [
            ...script("launch", [launch]),
            asked,
            ...script("reply", [respond]),
            finished,
            done,
          ];
      mount(messages, isChild ? child.chat_id : parent.chat_id);
      const exchanges = [
        ["Assignment", assignment],
        ["Question", prompt],
        ["Answer", reply],
        ["Result", summary],
      ];
      const rows = await screen.findAllByRole("article", {
        name: / from .+ to /u,
      });
      expect(rows).toHaveLength(4);
      rows.forEach((row, index) => {
        const [label, body] = exchanges[index];
        const fromChild = index % 2 === 1;
        expect(row).toHaveAccessibleName(
          `${label} from ${fromChild ? child.alias : parent.alias} to ${
            fromChild ? parent.alias : child.alias
          }`,
        );
        expect(row).toHaveAttribute(
          "data-direction",
          fromChild === isChild ? "outgoing" : "incoming",
        );
        expect(row).toHaveTextContent(body);
        expect(row.querySelector("button, a, img")).toBeNull();
        expect(row).not.toHaveTextContent(
          /answer with agent_message|call agent_result|Do not infer/u,
        );
      });
      if (isChild) expect(screen.getAllByText(summary)).toHaveLength(1);
      else {
        expect(screen.queryByTestId("background-agent-inline")).toBeNull();
        const [launchCard] = screen.getAllByTestId("script-card");
        fireEvent.click(within(launchCard).getByTestId("transcript-toggle"));
        expect(
          within(launchCard).getByTestId("background-agent-inline"),
        ).toBeVisible();
        expect(
          screen.getAllByRole("article", { name: /Assignment from/u }),
        ).toHaveLength(1);
      }
    },
  );

  it("keeps a routed completion at the end even when linked to a direct launch card", async () => {
    mount([
      ...tools(
        "subagent",
        "launch",
        { task: assignment },
        "Launched",
        launch.native.extra,
      ),
      asked,
      finished,
      done,
    ]);
    expect(
      await screen.findByRole("article", {
        name: "Result from otter-41 to fern-27",
      }),
    ).toHaveTextContent(summary);
    expect(screen.getByTestId("background-agent-inline")).toBeInTheDocument();
  });

  it("breaks the right script out of a group even for a late result", () => {
    const calls = [
      call("tree", "before"),
      call("cat", "more"),
      call("python", "delivery"),
      call("glob", "after"),
      call("web", "last"),
    ];
    const previous: ChatMessages = [
      { role: "assistant", content: "", message_id: "call", tool_calls: calls },
      done,
    ];
    const items = buildDisplayItems(previous, false);
    expect(groupToolRuns(items)[0].type).toBe("tool_run");
    const next = [...previous, script("delivery", [respond])[1]];
    const updated =
      tryIncrementalDisplayItemsUpdate(previous, next, items, false) ??
      buildDisplayItems(next, false);
    const groups = groupToolRuns(updated);
    expect(groups.map((item) => item.type)).toEqual([
      "tool_run",
      "assistant",
      "tool_run",
      "assistant",
    ]);
    expect(groups[1]).toMatchObject({ view: { toolCalls: [calls[2]] } });
  });

  it("keeps a late Python roster inside the short run", () => {
    const previous: ChatMessages = [
      {
        role: "assistant",
        content: "",
        message_id: "call",
        tool_calls: [
          call("tree", "before"),
          call("python", "roster"),
          call("cat", "after"),
        ],
      },
      done,
    ];
    const items = buildDisplayItems(previous, false);
    const list = native(1, "agent_list", {}, { agent_dialog_roster: children });
    const next = [...previous, script("roster", [list])[1]];
    const updated =
      tryIncrementalDisplayItemsUpdate(previous, next, items, false) ??
      buildDisplayItems(next, false);
    expect(groupToolRuns(updated).map((item) => item.type)).toEqual([
      "tool_run",
      "assistant",
    ]);
  });

  it.each([
    { seq: 42 },
    { call_id: "wrong" },
    { to: parent },
    { accepted: false },
  ])("ignores mismatched nested receipts %j", async (change) => {
    const wrong = {
      ...respond,
      native: {
        ...respond.native,
        extra: {
          delivery_receipt: {
            ...receipt("agent_message", answer),
            seq: 3,
            call_id: "py_run_3",
            ...change,
          },
        },
      },
    };
    mount(script("wrong", [wrong]));
    const scriptCard = await screen.findByTestId("script-card");
    fireEvent.click(within(scriptCard).getByTestId("transcript-toggle"));
    expect(screen.queryByRole("article", { name: /Answer from/u })).toBeNull();
  });

  it("preserves old agent headers but does not convert user prose, foreign notices or unmarked assistant output", async () => {
    const body = "[message from parent]\nKeep testing";
    mount([
      event("agents.message", body),
      event(
        "agents.notice",
        "[subagent question] agent child-3 asks: Which file?",
      ),
      event("agents.progress", "[subagent note] agent child-3: All done"),
      { role: "user", content: body },
      event("unrelated", body, answer),
      { role: "assistant", content: summary },
    ]);
    expect(
      await screen.findByRole("article", { name: "Message from Parent" }),
    ).toHaveTextContent("Keep testing");
    expect(
      screen.getByRole("article", { name: "Question from child-3" }),
    ).toHaveTextContent("Which file?");
    expect(
      screen.getByRole("article", { name: "Note from child-3" }),
    ).toHaveTextContent("All done");
    expect(
      screen.queryByRole("article", { name: /Answer from|Result from/u }),
    ).toBeNull();
  });
});

const children = {
  rows: [
    { agent_id: "bgagent-1", title: "Test palette", status: "✅ completed" },
    { agent_id: "bgagent-2", title: "Draft notes", status: "⏹ cancelled" },
    {
      agent_id: "bgagent-3",
      title: "Compare shades",
      status: "⏸ budget stopped (stored status: failed)",
    },
  ],
};
const seat = { team: "palette", role: "tester", action: "claim" };
const grant = {
  team: seat.team,
  role: seat.role,
  authority: "mail",
  member_agent_id: child.agent_id,
  recipient_chat_id: parent.chat_id,
};
const card = { card_id: "T-3" };
const agent = { agent_id: child.agent_id };
const taskAssignment = { ...brief, kind: "task_assignment" };
const taskQuestion = { ...question, kind: "planner_question" };
const taskAnswer = { ...answer, kind: "planner_reply" };
const taskFinished = { ...result, kind: "task_finished", status: "done" };
const mail = { ...brief, kind: "chat_mail", question_id: "r-3" };

function lifecycle(action: string, seq: number) {
  const status =
    action === "close"
      ? "closed"
      : action === "inspect"
        ? "completed"
        : "queued";
  return native(
    seq,
    "agent_lifecycle",
    {
      ...agent,
      action,
      ...(action === "continue" && { instruction: "Compare against indigo" }),
    },
    {},
    JSON.stringify(
      resumeReceipt({
        ...agent,
        action,
        status,
        accepted: action !== "inspect",
        cap_stop: null,
      }),
    ),
  );
}
function mailCall(seq: number, action: string) {
  return {
    ...pythonCall,
    seq,
    tool: `engine.chats.${action}`,
    call_id: `mail-${seq}`,
    status: "ok" as const,
  };
}
function sentMail(seq: number, mail_kind: string, text: string) {
  return {
    ...receipt(
      "chat_mail",
      { ...mail, status: mail_kind === "reply" ? "done" : mail_kind },
      "delivered",
    ),
    mail_kind,
    seq,
    call_id: `mail-${seq}`,
    text,
  };
}
function incomingMail(kind: string) {
  return event(
    "chat.mail",
    `[${kind} from fern-27] Please review the swatches`,
    { ...mail, status: kind },
    {
      mail: {
        kind,
        from_chat: parent.chat_id,
        from_alias: parent.alias,
        request_id: "r-3",
      },
    },
  );
}
function pythonRow(
  name: string,
  args: Record<string, unknown>,
  content: string,
  extra: Record<string, unknown> = {},
) {
  return script("run", [native(1, name, args, extra, content)]);
}

function openNestedCalls() {
  const scriptCard = within(screen.getByTestId("script-card"));
  if (!scriptCard.queryByRole("list", { name: "Script calls" }))
    fireEvent.click(scriptCard.getByTestId("transcript-toggle"));
  const calls = within(scriptCard.getByRole("list", { name: "Script calls" }));
  for (const row of calls.getAllByRole("button", { expanded: false })) {
    fireEvent.click(row);
  }
}

const recordedCases: [string, ChatMessages, string, "details"?][] = [
  ["subagent", script("run", [launch]), assignment],
  [
    "agent_message",
    pythonRow(
      "agent_message",
      { to: child.agent_id, text: "Review the palette" },
      "Queued",
      {
        delivery_receipt: {
          ...receipt("agent_message", { ...brief, kind: "agent_message" }),
          call_id: "py_run_1",
          seq: 1,
        },
      },
    ),
    "Review the palette",
  ],
  [
    "agent_message · to parent",
    [
      event(
        "agents.progress",
        "[subagent note] agent bgagent-1 (otter-41, chat_id subchat-child): Tests compiled",
        { ...question, kind: "subagent_note" },
      ),
    ],
    "Tests compiled",
  ],
  ["agent_message · expects_reply", [asked], prompt],
  ["agent_message · reply_to", script("run", [respond]), reply],
  ["background result", [finished], summary],
  [
    "agent_result",
    pythonRow(
      "agent_result",
      agent,
      `# Agent Result: Palette\n- Status: ✅ completed\n- Agent ID: ${child.agent_id}\n- Kind: subagent\n\n${summary}\n`,
    ),
    summary,
  ],
  [
    "agent_lifecycle · continue",
    script("run", [lifecycle("continue", 1)]),
    "Compare against indigo",
  ],
  [
    "agent_approval",
    [
      event("agents.approval", "Child needs command approval", {
        ...question,
        kind: "approval_request",
      }),
      ...pythonRow(
        "agent_approval",
        { action: "approve", request_id: "q-1" },
        JSON.stringify({
          ...agent,
          request_id: "q-1",
          decision: "approved",
          scope: "once",
        }),
      ),
    ],
    "Approved request q-1",
    "details",
  ],
  [
    "agent_message · peer",
    [
      event(
        "agents.message",
        "[message from peer fern-27 · chat_id chat-parent]\nKeep cobalt",
        { ...brief, kind: "agent_message" },
        { from: "peer" },
      ),
    ],
    "Keep cobalt",
  ],
  [
    "wait",
    tools(
      "wait",
      "wait",
      { target: { kind: "agents", agent_ids: [child.agent_id] } },
      JSON.stringify({
        target: "agents",
        outcome: "timed_out",
        evidence: "Waiting for a child.",
      }),
    ),
    "Timed out",
  ],
  [
    "agent_cancel",
    pythonRow(
      "agent_cancel",
      agent,
      `✓ Cancel requested for: ${child.agent_id}.`,
    ),
    "Cancel requested",
    "details",
  ],
  [
    "agent_lifecycle · inspect / recover / close",
    script("run", [
      lifecycle("inspect", 1),
      lifecycle("recover", 2),
      lifecycle("close", 3),
    ]),
    "Recovery queued",
    "details",
  ],
  [
    "agent_peer_grant",
    pythonRow(
      "agent_peer_grant",
      { recipient_root: "chat-out", authority: "mail", ttl_secs: 3600 },
      "Directional peer Mail authority granted for 3600s.",
    ),
    "chat-out",
    "details",
  ],
  [
    "team_seat",
    pythonRow("team_seat", seat, "Claimed", {
      team_seat: {
        ...seat,
        result: "claimed",
        member_chat_id: child.chat_id,
        members: [],
      },
    }),
    "Team seat claim recorded",
    "details",
  ],
  [
    "team_role_grant",
    pythonRow("team_role_grant", grant, "Recorded", {
      team_role_grant: {
        ...grant,
        member_chat_id: null,
        recipient_agent_id: null,
      },
    }),
    "Role grant receipt recorded",
    "details",
  ],
  [
    "agent_status",
    pythonRow(
      "agent_status",
      agent,
      `# Subagent: Review\n- Status: 🟢 running\n- Agent ID: ${child.agent_id}\n- Progress: Comparing swatches`,
    ),
    "Comparing swatches",
    "details",
  ],
  [
    "agent_list",
    pythonRow("agent_list", {}, "Stored summary", {
      agent_dialog_roster: children,
    }),
    "Test palette",
    "details",
  ],
  [
    "agents_overview",
    pythonRow(
      "agents_overview",
      {},
      `# Agents Overview\n\n- ${child.agent_id} — Subagent: Color tests — 🟢 running — step 7 — tool: cat — targets: - — questions: 1`,
    ),
    "Color tests",
    "details",
  ],
  [
    "agent_mailbox",
    pythonRow("agent_mailbox", {}, "Mailbox", {
      mailbox: {
        offset: 0,
        limit: 5,
        total: 2,
        rows: [
          { delivery_id: "m-1", status: "delivered" },
          { delivery_id: "m-2", status: "expired" },
        ],
      },
    }),
    "Expired",
    "details",
  ],
  [
    "spawn_agent",
    pythonRow(
      "spawn_agent",
      card,
      JSON.stringify({
        ...card,
        ...agent,
        agent_chat_id: child.chat_id,
        summary: "Agent queued: Design tokens",
        execution_state: "queued",
      }),
      {
        delivery_receipt: {
          ...receipt("spawn_agent", taskAssignment),
          ...card,
          seq: 1,
          call_id: "py_run_1",
        },
      },
    ),
    "Card T-3: Design tokens",
  ],
  [
    "agent_ask_planner",
    [
      event(
        "chat.task_agent_monitor",
        `Task agent raised a BLOCKING question on card T-3.\n\nQuestion:\n${prompt}`,
        taskQuestion,
        { ...card, kind: "blocking_question" },
      ),
    ],
    prompt,
  ],
  [
    "planner_reply",
    pythonRow(
      "planner_reply",
      { ...card, question_id: "q-1", answer: reply },
      "Reply recorded",
      {
        delivery_receipt: {
          ...receipt("planner_reply", taskAnswer),
          recorded: true,
          seq: 1,
          call_id: "py_run_1",
        },
      },
    ),
    reply,
  ],
  [
    "agent_finish",
    [
      event(
        "chat.task_agent_monitor",
        `**Task agent finished.**\n\n${summary}`,
        taskFinished,
        { kind: "agents_finished" },
      ),
    ],
    summary,
  ],
  [
    "check_agents",
    pythonRow(
      "check_agents",
      {},
      "P1 ✅  T-4   done-card              | done       | 4m ago\nshowing 1 of 1; no more pages",
    ),
    "T-4 · done-card",
    "details",
  ],
  [
    "task_questions_list",
    pythonRow(
      "task_questions_list",
      {},
      "# Unanswered Planner Questions\n\n| Card | Title | Question ID | Urgency | Question |\n|---|---|---|---|---|\n| `T-3` | Review | `q-1` | block | Indigo or cobalt? |",
    ),
    "Indigo or cobalt?",
    "details",
  ],
  [
    "board_discover",
    pythonRow(
      "board_discover",
      {},
      "coverage: partial\nprojection_unavailable: false\ncards:\n- task_id: colors\n  card_id: T-3\n  title: Palette review\n  column: doing",
    ),
    "T-3 · Palette review",
    "details",
  ],
  ["chats.mail · note", [incomingMail("note")], "Please review the swatches"],
  ["chats.mail · request", [incomingMail("request")], "r-3"],
  [
    "chats.mail · assignment",
    script("run", [mailCall(1, "mail")], {
      delivery_receipt: sentMail(1, "assignment", assignment),
    }),
    assignment,
  ],
  [
    "chats.reply",
    script("run", [mailCall(1, "reply")], {
      delivery_receipt: sentMail(1, "reply", reply),
    }),
    reply,
  ],
  ["chats.withdraw", [incomingMail("withdrawn")], "withdrew request r-3"],
  ["chats.branch", [incomingMail("branch")], "branched"],
];

describe("recorded Agent messaging paths", () => {
  it("covers each gallery entry through the transcript, without using the gallery as input", () => {
    expect(recordedCases.map(([id]) => id)).toEqual(
      agentDialogGalleryCases.map((sample) => sample.id),
    );
  });
  it.each(recordedCases)(
    "renders %s via its production adapter",
    async (id, messages, expected, visibility) => {
      const sample = agentDialogGalleryCases.find((item) => item.id === id);
      if (!sample) throw new Error(id);
      const view = mount([...messages, done]);
      await screen.findByText(done.content);
      const selector =
        sample.shape === "bubble"
          ? "article[data-direction]"
          : sample.shape === "note"
            ? '[role="note"]'
            : `.${dialogStyles.card}`;
      if (visibility === "details") {
        expect(
          screen.getByTestId("script-card").querySelector(selector),
        ).toBeNull();
        openNestedCalls();
      }
      const rendered = Array.from(view.container.querySelectorAll(selector));
      expect(rendered).toHaveLength(sample.dialogs.length);
      expect(rendered.map((row) => row.textContent).join(" ")).toContain(
        expected,
      );
      for (const [index, row] of rendered.entries()) {
        const reference = sample.dialogs[index];
        if (reference.variant === "bubble") {
          if (visibility !== "details")
            expect(row.closest('[data-testid="script-card"]')).toBeNull();
          expect(row).toHaveAttribute("data-direction", reference.direction);
          expect(row).toHaveAccessibleName(
            new RegExp(`^${reference.label} from `, "u"),
          );
        }
        expect(row.querySelector("button, a, iframe, [tabindex]")).toBeNull();
      }
    },
  );
});

describe("Python delivery previews and on-demand operations", () => {
  it("does not promote branch or withdrawal operations to messages", async () => {
    mount(
      script("mail", [mailCall(1, "withdraw"), mailCall(2, "goal_control")], {
        delivery_receipts: [
          sentMail(1, "withdrawn", "Request withdrawn"),
          sentMail(2, "branch", "[branch from fern-27] Try another palette"),
        ],
      }),
    );
    expect(await screen.findByTestId("script-card")).toBeVisible();
    expect(screen.queryByRole("note")).toBeNull();
    expect(screen.queryByRole("article", { name: /from fern-27/u })).toBeNull();
  });

  it.each([
    "Agent finished with status completed.",
    "This child was closed by its parent, not finished. Nothing was produced by this generation; its saved history, goal and plan remain resumable.",
  ])(
    "does not attribute a generated result placeholder to the child: %s",
    async (body) => {
      mount(
        pythonRow(
          "agent_result",
          agent,
          `# Agent Result: Palette\n- Status: completed\n- Agent ID: ${child.agent_id}\n\n${body}\n`,
        ),
      );
      expect(await screen.findByTestId("script-card")).toBeVisible();
      expect(
        screen.queryByRole("article", { name: /Result from/u }),
      ).toBeNull();
    },
  );
  const address = { seq: 1, call_id: "py_run_1" };

  it("keeps authored task questions and reports, not adjacent management notes", async () => {
    const questionCall = native(
      1,
      "agent_ask_planner",
      { ...card, question: prompt },
      {
        delivery_receipt: {
          ...address,
          ...receipt("agent_ask_planner", taskQuestion, "recorded"),
          recorded: true,
        },
      },
    );
    const report = native(
      3,
      "agent_finish",
      { report: { summary } },
      {
        delivery_receipt: {
          seq: 3,
          call_id: "py_run_3",
          ...receipt("agent_finish", taskFinished),
        },
      },
    );
    mount(script("task", [report, lifecycle("inspect", 2), questionCall]));
    const rows = await screen.findAllByRole("article", {
      name: / from .+ to /u,
    });
    expect(rows).toHaveLength(2);
    expect(rows[0]).toHaveTextContent(prompt);
    expect(rows[1]).toHaveTextContent(summary);
    expect(screen.queryByRole("note")).toBeNull();
  });

  const steering = native(
    1,
    "agent_steer",
    { ...card, message: "Use **cobalt**" },
    {
      delivery_receipt: {
        ...address,
        ...card,
        kind: "agent_steer",
        route: { ...brief, kind: "agent_steer" },
        to: child,
        outcome: "queued",
        reached: true,
      },
    },
  );
  const broadcast = native(
    2,
    "task_broadcast",
    { message: "Update all swatches" },
    {
      delivery_receipts: {
        kind: "task_broadcast",
        notified: 5,
        total: 6,
        cards: Array.from({ length: 6 }, (_, i) => ({
          seq: 2,
          call_id: "py_run_2",
          card_id: `T-${i}`,
          title: `Shade ${i}`,
          route: { ...brief, kind: "task_broadcast" },
          to: child,
          outcome: i === 5 ? "failed" : "delivered",
          reason: i === 5 ? "Agent stopped" : null,
          reached: i !== 5,
        })),
      },
    },
  );
  it("shows each matched receipt, body and card ID once even after expansion and pagination", async () => {
    mount([...script("board", [broadcast, steering]), done]);
    const steer = await screen.findByRole("list", { name: "Steering" });
    const cards = screen.getByRole("list", {
      name: "5 of 6 board agents reached",
    });
    expect(steer).toHaveTextContent("T-3");
    expect(steer).toHaveTextContent("fern-27 → otter-41");
    expect(cards).toHaveTextContent("T-0 · Shade 0");
    expect(
      steer.compareDocumentPosition(cards) & Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
    expect(screen.getByText("cobalt", { selector: "strong" })).toBeVisible();
    fireEvent.click(screen.getByRole("button", { name: "Next cards" }));
    expect(cards).toHaveTextContent("T-5 · Shade 5");
    expect(cards).toHaveTextContent("Agent stopped");
    fireEvent.click(
      within(screen.getByTestId("script-card")).getByTestId(
        "transcript-toggle",
      ),
    );
    expect(screen.getByRole("list", { name: "Steering" })).toBe(steer);
    expect(
      screen.getByRole("list", { name: "5 of 6 board agents reached" }),
    ).toBe(cards);
    expect(screen.getAllByTestId("agentic-tool-message")).toHaveLength(2);
  });
  it("only uses the matching mail call’s receipt, including in a mixed Python result", async () => {
    mount(
      script(
        "mail",
        [mailCall(1, "mail"), mailCall(2, "reply"), mailCall(3, "mail")],
        {
          delivery_receipts: [
            sentMail(2, "reply", reply),
            sentMail(1, "note", "Check these"),
            { ...sentMail(3, "note", "Wrong"), seq: 2 },
          ],
        },
      ),
    );
    const rows = await screen.findAllByRole("article", {
      name: / from fern-27 to otter-41/u,
    });
    expect(rows).toHaveLength(2);
    expect(rows[0]).toHaveTextContent("Check these");
    expect(rows[0].querySelector("time")).toHaveAttribute(
      "datetime",
      new Date(pythonCall.started_at_ms).toISOString(),
    );
    expect(rows[1]).toHaveTextContent(reply);
    expect(screen.queryByText("Wrong")).toBeNull();
  });
  it("keeps a rejected mail receipt visible without attributing its text to the sender", async () => {
    mount(
      script("mail", [mailCall(1, "mail")], {
        delivery_receipt: {
          ...sentMail(1, "note", "Never delivered"),
          outcome: "sealed",
          accepted: false,
        },
      }),
    );
    expect(await screen.findByRole("note")).toHaveTextContent(
      /mail not sent · sealed/i,
    );
    expect(screen.queryByRole("article", { name: /from fern-27/u })).toBeNull();
    expect(screen.queryByText("Never delivered")).toBeNull();
  });

  it("does not turn a recorded but undelivered planner reply into speech", async () => {
    mount(
      pythonRow(
        "planner_reply",
        { ...card, question_id: "q-1", answer: reply },
        "Reply recorded",
        {
          delivery_receipt: {
            ...receipt("planner_reply", taskAnswer, "no_live_session"),
            seq: 1,
            call_id: "py_run_1",
            recorded: true,
            accepted: false,
          },
        },
      ),
    );
    expect(await screen.findByTestId("script-card")).toBeVisible();
    expect(screen.queryByRole("article", { name: /Answer from/u })).toBeNull();
  });

  it("binds assignment and native messages to each call and never promotes failed, denied, pending or preview cases", async () => {
    const calls = [
      { ...launch, status: "denied" as const },
      { ...ask, status: "running" as const },
      { ...respond, native: { ...respond.native, tool_failed: true } },
      native(
        4,
        "subagent",
        { task: "Unlaunched", action: "preview" },
        {
          ...launch.native.extra,
          delivery_receipt: {
            ...receipt("subagent", brief),
            seq: 4,
            call_id: "py_run_4",
          },
        },
      ),
    ];
    mount(script("inactive", calls));
    expect(await screen.findByTestId("script-card")).toBeVisible();
    expect(screen.queryByRole("article", { name: / from .+ to /u })).toBeNull();
    expect(screen.queryByTestId("background-agent-inline")).toBeNull();
  });
  it.each([true, false])(
    "reads only recorded rows, never the live pool or a legacy table, flat=%s",
    async (flat) => {
      const meta = { agent_dialog_roster: children };
      const messages = flat
        ? tools("agent_list", "list", {}, "# Historical snapshot", meta)
        : pythonRow("agent_list", {}, "# Historical snapshot", meta);
      mount([...messages, done]);
      if (!flat) {
        await screen.findByText(done.content);
        expect(screen.queryByRole("list", { name: "Subagents" })).toBeNull();
        openNestedCalls();
      }
      const list = await screen.findByRole("list", { name: "Subagents" });
      const rows = within(list).getAllByRole("listitem");
      expect(rows).toHaveLength(3);
      expect(rows[0]).toHaveTextContent("bgagent-1Test paletteDone");
      expect(rows[0].querySelector(".lucide-check")).not.toBeNull();
      expect(rows[1]).toHaveTextContent("Draft notesCancelled");
      expect(rows[2]).toHaveTextContent(
        "budget stopped (stored status: failed)",
      );
      expect(list.querySelector("a,button")).toBeNull();
      fireEvent.click(
        within(screen.getByTestId("agentic-tool")).getByTestId(
          "transcript-toggle",
        ),
      );
      expect(screen.getByRole("list", { name: "Subagents" })).toBe(list);
    },
  );
  it.each([
    {},
    { rows: null },
    { rows: [children.rows[0], children.rows[0]] },
    { rows: [{ agent_id: "bad", status: 3, title: "Bad" }] },
  ])("does not promote an invalid agent_list snapshot %j", async (data) => {
    mount(
      tools("agent_list", "list", {}, "Quarantine warning", {
        agent_dialog_roster: data,
      }),
    );
    expect(await screen.findByTestId("agentic-tool")).toBeVisible();
    expect(screen.queryByRole("list", { name: "Subagents" })).toBeNull();
    fireEvent.click(screen.getByTestId("transcript-toggle"));
    expect(screen.getByTestId("transcript-raw")).toBeVisible();
  });
  it("keeps recorded planner replies distinct from a user pasting identical text", () => {
    const delivery = {
      source: "planner_reply",
      id: "planner-reply:task:T-3:q-1",
    };
    const wire = {
      role: "user" as const,
      content: `[Planner REPLY to q-1 from fern-27 · chat_id chat-parent] ${reply}`,
      delivery,
      route: taskAnswer,
    };
    const items = buildDisplayItems(
      [{ role: "user", content: wire.content }, normalizeMessage(wire)],
      false,
    );
    expect(items).toMatchObject([
      { type: "user", isLastUser: true },
      {
        type: "event",
        dialog: { direction: "incoming", label: "Answer", body: reply },
      },
    ]);
    const mismatched = { ...wire, route: brief };
    expect(
      buildDisplayItems([normalizeMessage(mismatched)], false)[0].type,
    ).toBe("user");
  });
});
