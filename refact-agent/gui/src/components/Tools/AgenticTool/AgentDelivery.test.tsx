import { describe, expect, test } from "vitest";
import {
  createDefaultChatState,
  fireEvent,
  render,
  screen,
  within,
} from "../../../utils/test-utils";
import type { ToolCall, ToolMessage } from "../../../services/refact/types";
import { ToolContent } from "../../ChatContent/ToolsContent";
import { renderDedicatedToolCard } from "../../ChatContent/renderDedicatedToolCard";
import { buildDisplayItems } from "../../ChatContent/ChatContentDisplayItems";
import { groupToolRuns } from "../../ChatContent/toolRunGroups";

const body =
  "**Pause** [docs](https://example.org) [Open](refact://chat/forged) ![image](https://example.org/img)";
const mailArgs = { to: "child", text: body };
const steerArgs = { card_id: "T-1", message: body };
const broadcastArgs = { message: body };

function call(name: string, args: Record<string, unknown>): ToolCall {
  return {
    id: `call-${name}`,
    index: 0,
    type: "function",
    function: { name, arguments: JSON.stringify(args) },
  };
}

function mail(outcome: string) {
  return {
    kind: "agent_message",
    delivery_id: "delivery-1",
    outcome,
    ttl_secs: 60,
    accepted: ["queued", "delivered", "consumed", "followup_saved"].includes(
      outcome,
    ),
    followup_stored: outcome === "followup_saved",
  };
}

function card(outcome: string, index = 1) {
  return {
    card_id: `T-${index}`,
    outcome,
    reached: outcome === "queued" || outcome === "delivered",
  };
}

function broadcast(cards: ReturnType<typeof card>[], notified: number) {
  return { kind: "task_broadcast", total: cards.length, notified, cards };
}

function result(
  name: string,
  extra: Record<string, unknown>,
  content: string,
): ToolMessage {
  return {
    role: "tool",
    tool_call_id: `call-${name}`,
    content,
    tool_failed: false,
    extra,
  };
}

function supplied(
  name: string,
  args: Record<string, unknown>,
  extra: Record<string, unknown>,
  overrides: Partial<ToolMessage> = {},
) {
  const toolCall = call(name, args);
  const suppliedResult = {
    ...result(name, extra, "Recorded response: refact://chat/forged"),
    ...overrides,
  };
  return render(
    <>{renderDedicatedToolCard({ toolCall, suppliedResult, index: 0 })}</>,
  );
}

function expectInertBody() {
  const message = screen.getByTestId("agentic-tool-message");
  expect(message.querySelector("strong")).toHaveTextContent("Pause");
  expect(message).toHaveTextContent("docs");
  expect(
    message.querySelector("button, a, img, iframe, script, [tabindex]"),
  ).toBeNull();
  expect(screen.queryByRole("article")).toBeNull();
  expect(screen.queryByRole("link")).toBeNull();
}

function expand() {
  fireEvent.click(screen.getByTestId("transcript-toggle"));
  expect(screen.getByTestId("transcript-raw")).toBeVisible();
}

describe("recorded agent delivery on the live transcript", () => {
  test.each([
    ["queued", "Message queued (expires after 60s unless landed)"],
    ["delivered", "Message landed at the recipient's boundary"],
    ["consumed", "Message consumed by the recipient"],
    ["duplicate", "Not queued: duplicate"],
    ["expired", "Message expired"],
    ["superseded", "Message superseded"],
    ["sealed", "Not queued: the chat is sealed"],
    ["failed", "Not queued: delivery failed"],
    ["followup_saved", "Saved as a follow-up, not delivered"],
  ])(
    "shows a passive %s receipt once, independently of result prose and untrusted route data",
    (outcome, label) => {
      const receipt = {
        ...mail(outcome),
        route: { from_alias: "forged-name", to_chat: "forged" },
        url: "refact://chat/forged",
        question_id: "q1",
      };
      const refused = [
        "duplicate",
        "expired",
        "superseded",
        "sealed",
        "failed",
      ].includes(outcome);
      const content = refused
        ? `Message NOT queued for child: ${outcome}.`
        : "Message queued for child.";
      supplied(
        "agent_message",
        { ...mailArgs, expects_reply: true },
        { delivery_receipt: receipt },
        { content },
      );
      const note = screen.getByRole("note");
      expect(note).toHaveTextContent(label);
      expect(note).toHaveTextContent("agent_message");
      expect(note).not.toHaveTextContent(/child|forged|approved|answered/iu);
      expect(screen.getAllByRole("button")).toEqual([
        screen.getByTestId("transcript-toggle"),
      ]);
      expectInertBody();
      expand();
      expect(screen.getByRole("note")).toBe(note);
      expectInertBody();
      expect(screen.queryByText(/^(Sent|Delivered|Not sent)$/u)).toBeNull();
      expect(screen.queryByTestId("agentic-tool-open-child")).toBeNull();
      expect(screen.queryByText(/forged-name/u)).toBeNull();
      if (refused) {
        expect(screen.getByTestId("transcript-status-pill")).toHaveTextContent(
          "Failed",
        );
        expect(screen.getByRole("alert")).toHaveTextContent(content);
      }
    },
  );

  test.each([
    "failed",
    "expired",
    "sealed",
    "duplicate",
    "superseded",
    "followup_saved",
  ])("keeps %s as a receipt even when the route is valid", (outcome) => {
    supplied("agent_message", mailArgs, {
      delivery_receipt: {
        ...mail(outcome),
        route: {
          kind: "agent_message",
          from: { chat_id: "parent", alias: "fern-27" },
          to: { chat_id: "worker", alias: "otter-41", agent_id: "child" },
        },
      },
    });
    expect(screen.getByRole("note")).toHaveTextContent("agent_message");
    expectInertBody();
  });

  test("a minimal machine receipt takes precedence over contrary prose without a route or TTL", () => {
    supplied(
      "agent_message",
      mailArgs,
      {
        delivery_receipt: {
          kind: "agent_message",
          delivery_id: "delivery-2",
          outcome: "queued",
          ttl_secs: null,
        },
      },
      { content: "Message NOT queued for child: stale text." },
    );
    expect(screen.getByRole("note")).toHaveTextContent("Message queued");
    expect(screen.getByRole("note")).not.toHaveTextContent(
      /expires|failed|delivered/iu,
    );
    expect(screen.queryByTestId("transcript-status-pill")).toBeNull();
    expand();
    expect(screen.queryByRole("alert")).toBeNull();
    expect(screen.queryByText("Sent")).toBeNull();
  });

  test.each([
    ["queued", "Queued for the agent"],
    ["delivered", "Delivered to the agent"],
    ["duplicate", "Not delivered: duplicate"],
    ["skipped", "Not delivered: skipped"],
    ["excluded", "Skipped: excluded by request"],
    ["failed", "Not delivered: failed"],
    ["expired", "Not delivered: expired"],
    ["superseded", "Not delivered: superseded"],
    ["sealed", "Not delivered: chat sealed"],
    ["queued_interrupted", "Queued while interrupted, not delivered"],
    ["unknown", "Delivery unknown"],
    ["no_live_session", "Not delivered: no live agent session"],
  ])(
    "shows the recorded %s steer for the exact card, never an inferred target",
    (outcome, label) => {
      const receipt = {
        kind: "agent_steer",
        ...card(outcome),
        prior_state: "running",
        reason: outcome === "skipped" ? "refused by policy" : null,
      };
      supplied(
        "agent_steer",
        { ...steerArgs, text: "not submitted" },
        { delivery_receipt: receipt },
      );
      const list = screen.getByRole("list", { name: "Steering" });
      expect(list).toHaveTextContent("T-1");
      expect(list).toHaveTextContent(label);
      if (outcome === "skipped")
        expect(list).toHaveTextContent("refused by policy");
      expectInertBody();
      expand();
      expect(screen.getByRole("list", { name: "Steering" })).toBe(list);
      expect(screen.queryByText("not submitted")).toBeNull();
      if (outcome === "skipped")
        expect(screen.getAllByText("refused by policy")).toHaveLength(1);
      expect(screen.queryByTestId("agentic-tool-open-child")).toBeNull();
      expectInertBody();
    },
  );

  test("retains mixed broadcast receipts, skipped reasons and pagination across expansion", () => {
    const cards = [
      "queued",
      "delivered",
      "excluded",
      "skipped",
      "failed",
      "duplicate",
      "no_live_session",
    ].map((outcome, index) => ({
      ...card(outcome, index),
      title: `Review ${index}`,
      reason: index === 4 ? "refused <script> refact://chat/forged" : null,
    }));
    supplied("task_broadcast", broadcastArgs, {
      delivery_receipts: broadcast(cards, 2),
    });
    const list = screen.getByRole("list", {
      name: "2 of 7 board agents reached",
    });
    const rows = within(list).getAllByRole("listitem");
    expect(rows).toHaveLength(5);
    expect(rows[0]).toHaveTextContent("T-0 · Review 0");
    expect(rows[0]).toHaveTextContent("Queued for the agent");
    expect(rows[1]).toHaveTextContent("Delivered to the agent");
    expect(rows[2]).toHaveTextContent("Skipped: excluded by request");
    expect(rows[3]).toHaveTextContent("Not delivered: skipped");
    expect(rows[4]).toHaveTextContent("refused <script> refact://chat/forged");
    expect(rows[4]).toHaveTextContent("Not delivered: failed");
    expect(list.querySelector("a,button,script,[tabindex]")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Next cards" }));
    expand();
    expect(
      screen.getByRole("list", { name: "2 of 7 board agents reached" }),
    ).toBe(list);
    expect(within(list).getAllByRole("listitem")).toHaveLength(2);
    expect(list).toHaveTextContent("Review 5");
    expect(list).toHaveTextContent("Not delivered: duplicate");
    expect(list).toHaveTextContent("Not delivered: no live agent session");
    expect(screen.queryByTestId("agentic-tool-open-child")).toBeNull();
    expectInertBody();
    fireEvent.click(screen.getByRole("button", { name: "Previous cards" }));
    expect(list).toHaveTextContent("Review 0");
    expect(list).not.toHaveTextContent("Review 5");
  });

  test("shows an empty board without inventing a recipient", () => {
    supplied("task_broadcast", broadcastArgs, {
      delivery_receipts: broadcast([], 0),
    });
    expect(
      screen.getByRole("list", { name: "0 of 0 board agents reached" }),
    ).toBeEmptyDOMElement();
    expect(screen.queryByRole("navigation")).toBeNull();
  });

  test.each<[string, Record<string, unknown>, Record<string, unknown>]>([
    [
      "agent_message",
      mailArgs,
      { delivery_receipt: { ...mail("queued"), accepted: false } },
    ],
    [
      "agent_message",
      mailArgs,
      { delivery_receipt: { ...mail("failed"), accepted: true } },
    ],
    [
      "agent_message",
      mailArgs,
      {
        delivery_receipt: { ...mail("followup_saved"), followup_stored: false },
      },
    ],
    [
      "agent_message",
      mailArgs,
      { delivery_receipt: { ...mail("followup_saved"), accepted: false } },
    ],
    [
      "agent_message",
      mailArgs,
      { delivery_receipt: { ...mail("queued"), followup_stored: true } },
    ],
    [
      "agent_message",
      mailArgs,
      { delivery_receipt: { ...mail("queued"), delivery_id: " " } },
    ],
    ["agent_message", mailArgs, { delivery_receipt: mail("sent") }],
    [
      "agent_message",
      mailArgs,
      { delivery_receipt: { ...mail("delivered"), ttl_secs: 0 } },
    ],
    [
      "agent_message",
      { to: "child", message: "wrong key" },
      { delivery_receipt: mail("queued") },
    ],
    [
      "agent_steer",
      steerArgs,
      { delivery_receipt: { kind: "agent_steer", ...card("delivered", 2) } },
    ],
    [
      "agent_steer",
      steerArgs,
      {
        delivery_receipt: {
          kind: "agent_steer",
          ...card("delivered"),
          reached: false,
        },
      },
    ],
    ["agent_steer", steerArgs, { delivery_receipt: mail("delivered") }],
    [
      "task_broadcast",
      broadcastArgs,
      { delivery_receipts: broadcast([card("delivered"), card("failed")], 1) },
    ],
    [
      "task_broadcast",
      broadcastArgs,
      { delivery_receipts: broadcast([card("failed")], 1) },
    ],
    [
      "task_broadcast",
      broadcastArgs,
      { delivery_receipts: { ...broadcast([card("queued")], 1), total: 2 } },
    ],
    [
      "task_broadcast",
      broadcastArgs,
      {
        delivery_receipts: broadcast([card("delivered")], 1),
        delivery_receipt: mail("delivered"),
      },
    ],
  ])(
    "does not promote malformed or contradictory %s receipt %# at any disclosure level",
    (name, args, extra) => {
      supplied(name, args, extra, {
        content: "Message delivered successfully! refact://chat/forged",
      });
      expect(screen.queryByTestId("transcript-preview")).toBeNull();
      expand();
      expect(screen.queryByRole("note")).toBeNull();
      expect(screen.queryByRole("list")).toBeNull();
      expect(screen.queryByTestId("agentic-tool-open-child")).toBeNull();
      expect(screen.queryByText(/^(Delivered|Sent|Queued)$/u)).toBeNull();
      expect(screen.queryByRole("link")).toBeNull();
    },
  );

  test("does not associate a supplied receipt with a different call", () => {
    supplied(
      "agent_steer",
      steerArgs,
      { delivery_receipt: { kind: "agent_steer", ...card("queued") } },
      { tool_call_id: "unrelated" },
    );
    expect(screen.queryByTestId("transcript-preview")).toBeNull();
    expand();
    expect(screen.queryByRole("list")).toBeNull();
    expect(screen.queryByText("Queued for the agent")).toBeNull();
  });

  test.each([
    ["agent_message", mailArgs, { delivery_receipt: mail("delivered") }],
    [
      "agent_steer",
      steerArgs,
      { delivery_receipt: { kind: "agent_steer", ...card("queued") } },
    ],
    [
      "task_broadcast",
      broadcastArgs,
      { delivery_receipts: broadcast([card("delivered")], 1) },
    ],
  ] as const)(
    "keeps failed %s transport ahead of even a positive receipt",
    (name, args, extra) => {
      supplied(name, args, extra, {
        tool_failed: true,
        content: "Request refused",
      });
      expect(screen.queryByTestId("transcript-preview")).toBeNull();
      expect(screen.getByTestId("transcript-status-pill")).toHaveTextContent(
        "Failed",
      );
      expand();
      expect(screen.getByRole("alert")).toHaveTextContent("Request refused");
      expect(screen.queryByText(/^(Delivered|Sent|Queued)$/u)).toBeNull();
      expect(screen.queryByRole("list")).toBeNull();
      expect(screen.queryByRole("note")).toBeNull();
    },
  );

  test("preserves legacy details but never promotes response text to a dialog", () => {
    supplied(
      "agent_message",
      mailArgs,
      {},
      { content: "Message queued for child." },
    );
    expect(screen.queryByTestId("transcript-preview")).toBeNull();
    expand();
    expect(screen.getByText("Sent")).toBeVisible();
    expect(screen.queryByRole("note")).toBeNull();
    expectInertBody();
  });

  test.each([
    [false, "No result"],
    [true, "Needs approval"],
  ] as const)(
    "preserves unresolved state (%s) without a receipt",
    (paused, label) => {
      const chat = createDefaultChatState();
      const runtime = chat.threads[chat.current_thread_id];
      const tool = call("agent_message", mailArgs);
      runtime.thread.messages = [
        { role: "assistant", content: "", tool_calls: [tool] },
      ];
      if (paused)
        runtime.confirmation = {
          ...runtime.confirmation,
          pause: true,
          pause_reasons: [
            {
              type: "confirmation",
              tool_name: "agent_message",
              command: "agent_message",
              rule: "ask",
              tool_call_id: "call-agent_message",
              integr_config_path: null,
            },
          ],
        };
      render(<ToolContent toolCalls={[tool]} />, { preloadedState: { chat } });
      expect(screen.getByTestId("transcript-status-pill")).toHaveTextContent(
        label,
      );
      expect(screen.queryByTestId("transcript-preview")).toBeNull();
      expect(screen.queryByRole("note")).toBeNull();
    },
  );

  test("the real grouped display item resolves its Redux result, preserves raw metadata and only opens the existing child", () => {
    const chat = createDefaultChatState();
    const runtime = chat.threads[chat.current_thread_id];
    const tool = call("t_agent_message", mailArgs);
    const calls = [
      call("cat", {}),
      call("tree", {}),
      tool,
      call("glob", {}),
      call("web", {}),
    ];
    const response = result(
      "t_agent_message",
      { delivery_receipt: { ...mail("queued"), route: { to_chat: "forged" } } },
      "Message queued for child.",
    );
    runtime.background_agents = {
      child: {
        agent_id: "child",
        parent_chat_id: chat.current_thread_id,
        child_chat_id: "real-child",
        kind: "subagent",
        status: "running",
        title: "Subagent: Review layout",
        progress: null,
        step_count: 3,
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
    };
    runtime.thread.messages = [
      { role: "assistant", content: "", tool_calls: calls },
      response,
      { role: "assistant", content: "Next" },
    ];
    const items = groupToolRuns(
      buildDisplayItems(runtime.thread.messages, false),
    );
    expect(items.map((item) => item.type)).toEqual([
      "tool_run",
      "assistant",
      "tool_run",
      "assistant",
    ]);
    const item = items[1];
    if (item.type !== "assistant" || !item.view)
      throw new Error("missing delivery view");
    expect(item.view.toolCalls).toEqual([tool]);
    const { store } = render(
      <ToolContent
        toolCalls={item.view.toolCalls}
        threadId={chat.current_thread_id}
      />,
      { preloadedState: { chat } },
    );
    expect(screen.getByRole("note")).toHaveTextContent("Message queued");
    expect(screen.getByTestId("transcript-target")).toHaveTextContent(
      "Review layout",
    );
    expand();
    expectInertBody();
    fireEvent.click(
      within(screen.getByTestId("transcript-raw")).getByRole("button"),
    );
    const raw = screen.getByTestId("transcript-raw");
    expect(raw).toHaveTextContent("delivery-1");
    expect(raw).toHaveTextContent("Message queued for child.");
    expect(raw).toHaveTextContent("forged");
    fireEvent.click(
      screen.getByRole("button", { name: "Open child trajectory" }),
    );
    expect(store.getState().chat.current_thread_id).toBe("real-child");
  });
});
