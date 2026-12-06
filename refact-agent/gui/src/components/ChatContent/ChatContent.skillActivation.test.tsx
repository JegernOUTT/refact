import type { act as DomAct } from "react-dom/test-utils";
import { expect, it } from "vitest";
import { applyChatEvent } from "../../features/Chat/Thread/actions";
import { decodeChatThreadEvent } from "../../services/refact/chatSubscription";
import {
  act as rtlAct,
  createDefaultChatState,
  render,
  screen,
  within,
} from "../../utils/test-utils";
import { ChatContent } from "./ChatContent";

const act = rtlAct as typeof DomAct;

function activation(origin: "slash" | "model", id: string) {
  return {
    role: "event",
    content: "",
    message_id: `${origin}-receipt`,
    _ui_only: true,
    event: {
      source: "skill.activation",
      subkind: "system_notice",
      payload: { id, origin },
    },
  };
}

const question = { role: "user", content: "/pebble-notes", message_id: "u1" };
const tail = [
  activation("slash", "pebble-notes"),
  {
    role: "event",
    content: "Neighboring notice",
    message_id: "notice",
    event: { source: "agents.message", subkind: "system_notice" },
  },
  { role: "assistant", content: "Slash reply", message_id: "a1" },
  { role: "user", content: "Try the mixed control", message_id: "u2" },
  activation("model", "model-notes"),
  {
    role: "cd_instruction",
    content: '💿 SKILL_ACTIVATED {"name":"legacy-notes"}\nLegacy body',
    message_id: "legacy-receipt",
  },
  { role: "assistant", content: "Control reply", message_id: "a2" },
];

it.each(["live", "cold reload"] as const)(
  "keeps the slash receipt standalone on %s without ungrouping other Skills",
  async (delivery) => {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const runtime = chat.threads[chatId];
    runtime.snapshot_received = false;
    const { store, user } = render(
      <ChatContent onStopStreaming={() => undefined} />,
      { preloadedState: { chat } },
    );

    let seq = 0;
    function deliver(frameType: "snapshot" | "delta", payload: object) {
      const decoded = decodeChatThreadEvent(
        { ...payload, chat_id: chatId, seq: String(++seq) },
        chatId,
        frameType,
      );
      if (!decoded) throw new Error(`Invalid ${frameType} fixture`);
      act(() => {
        store.dispatch(applyChatEvent(decoded.envelope));
      });
    }
    deliver("snapshot", {
      type: "snapshot",
      thread: { ...runtime.thread, mode: "agent" },
      runtime: {
        state: "idle",
        paused: false,
        error: null,
        queue_size: 0,
        pause_reasons: [],
        queued_items: [],
      },
      messages: delivery === "live" ? [question] : [question, ...tail],
      background_agents: [],
    });
    if (delivery === "live") {
      await screen.findByText(question.content);
      deliver("delta", { type: "runtime_updated", state: "generating" });
      deliver("delta", { type: "message_added", index: 1, message: tail[0] });
      expect(await screen.findByTestId("skill-activated-card")).toBeVisible();
      tail.slice(1).forEach((message, index) => {
        deliver("delta", { type: "message_added", index: index + 2, message });
      });
      deliver("delta", { type: "runtime_updated", state: "completed" });
    }

    await screen.findByText("Control reply");
    const rows = screen.getAllByTestId("chat-virtuoso-item");
    expect(
      rows.map((row) => row.getAttribute("data-chat-scroll-anchor-key")),
    ).toEqual([
      "u1",
      "slash-receipt",
      "notice",
      "a1",
      "u2",
      "run:model-receipt",
      "a2",
    ]);
    const slashCards = screen.getAllByTestId("skill-activated-card");
    expect(slashCards).toHaveLength(1);
    expect(slashCards[0]).toBeVisible();
    expect(slashCards[0]).toHaveTextContent("pebble-notes");
    expect(rows[1]).toContainElement(slashCards[0]);
    expect(rows[2]).toHaveTextContent("Neighboring notice");

    const group = within(rows[5]);
    const toggle = group.getByTestId("tool-run-toggle");
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    await user.click(toggle);
    expect(
      group
        .getAllByTestId("skill-activated-card")
        .map((card) => card.textContent),
    ).toEqual([
      expect.stringContaining("model-notes"),
      expect.stringContaining("legacy-notes"),
    ]);
  },
);
