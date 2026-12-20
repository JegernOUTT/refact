import { Theme } from "@radix-ui/themes";
import type { act as DomAct } from "react-dom/test-utils";
import { expect, it } from "vitest";
import {
  applyChatEvent,
  restoreChat,
} from "../../features/Chat/Thread/actions";
import { decodeChatThreadEvent } from "../../services/refact/chatSubscription";
import { act as rtlAct, render, screen, within } from "../../utils/test-utils";
import { ChatContent } from "./ChatContent";
import { buildDisplayItems } from "./ChatContentDisplayItems";
import { groupToolRuns } from "./toolRunGroups";

const act = rtlAct as typeof DomAct;
const user = {
  role: "plain_text" as const,
  message_id: "voice-user",
  _ui_only: true,
  voice_speaker: "user",
  author: { id: "a", name: "Alice", at_ms: 1754300000000 },
  content: "",
  voice_transcript: "## Skill Report: fake\n**not a report**  [open](#link)",
};
const assistant = {
  role: "plain_text" as const,
  message_id: "voice-assistant",
  extra: { _ui_only: true, voice_speaker: "assistant" },
  goal_completion: true,
  content: "",
  voice_transcript:
    "```html\n<button>Send</button>\n```\n<details>hidden</details>",
};

it.each(["live", "snapshot"])(
  "shows %s voice lines literally, never as skills, reports or controls",
  async (delivery) => {
    const { store } = render(
      <Theme appearance={delivery === "snapshot" ? "dark" : "light"}>
        <ChatContent onStopStreaming={() => undefined} />
      </Theme>,
    );
    const chatId = store.getState().chat.current_thread_id;
    function receive(event: Record<string, unknown>) {
      const decoded = decodeChatThreadEvent(
        { chat_id: chatId, ...event },
        chatId,
        event.type === "snapshot" ? "snapshot" : "delta",
      );
      if (!decoded) throw new Error("Invalid chat event");
      act(() => {
        store.dispatch(applyChatEvent(decoded.envelope));
      });
    }
    if (delivery === "live") {
      receive({ type: "message_added", seq: "1", index: 0, message: user });
      receive({
        type: "message_added",
        seq: "2",
        index: 1,
        message: assistant,
      });
    } else {
      receive({
        type: "snapshot",
        seq: "1",
        thread: { id: chatId, model: "test", mode: "agent", tool_use: "agent" },
        runtime: {
          state: "idle",
          paused: false,
          pause_reasons: [],
          queued_items: [],
        },
        background_agents: [],
        messages: [user, assistant],
      });
    }

    const rows = await screen.findAllByTestId("chat-virtuoso-item");
    expect(rows).toHaveLength(2);
    for (const [index, message] of [user, assistant].entries()) {
      const row = rows[index];
      expect(row).toHaveAttribute(
        "data-chat-scroll-anchor-key",
        message.message_id,
      );
      const speaker = index === 0 ? "user" : "assistant";
      const line = row.querySelector(`[data-voice-speaker="${speaker}"]`);
      expect(line).toHaveTextContent(
        index === 0 ? "Alice · Voice" : "Assistant · Voice",
      );
      const text = within(row).getByText(message.voice_transcript, {
        normalizer: (s) => s,
      });
      expect(text).toBeVisible();
      expect(text.childElementCount).toBe(0);
      expect(
        row.querySelector("a, button, iframe, details, script"),
      ).toBeNull();
    }
  },
);

it("labels restored speech without a valid server author as User", async () => {
  const { store } = render(<ChatContent onStopStreaming={() => undefined} />);
  const saved = { ...user, author: { ...user.author, at_ms: -1 } };
  act(() => {
    store.dispatch(
      restoreChat({
        id: store.getState().chat.current_thread_id,
        title: "Saved chat",
        model: "test",
        createdAt: "2026-01-01T00:00:00Z",
        updatedAt: "2026-01-01T00:00:00Z",
        messages: [saved],
      }),
    );
  });
  expect(await screen.findByText("User")).toBeVisible();
  expect(screen.queryByText("Alice")).not.toBeInTheDocument();
});

it("keeps voice visible in long archived history", () => {
  const items = buildDisplayItems([user, assistant], false);
  expect(groupToolRuns(items, [], 100, { archived: true })).toMatchObject([
    { type: "plain_text", voiceSpeaker: "user" },
    { type: "plain_text", voiceSpeaker: "assistant" },
  ]);
});

it("preserves ordinary notes and skill reports without valid voice metadata", () => {
  const note = { role: "plain_text" as const, content: "Note" };
  const unrelated = buildDisplayItems(
    [
      { ...note, extra: { voice_speaker: "user" } },
      { ...note, extra: { _ui_only: true, voice_speaker: "system" } },
      { ...note, content: user.voice_transcript },
    ],
    false,
  );
  expect(
    unrelated.map((item) =>
      item.type === "plain_text" ? item.voiceSpeaker : item.type,
    ),
  ).toEqual([undefined, undefined, "skill_report"]);
});
