import { act as testingAct } from "@testing-library/react";
import type { act as domAct } from "react-dom/test-utils";
import { expect, test } from "vitest";
import { applyChatEvent } from "../../features/Chat/Thread/actions";
import { decodeChatThreadEvent } from "../../services/refact/chatSubscription";
import { render, screen } from "../../utils/test-utils";
import { ChatContent } from "./ChatContent";
import avatarStyles from "../ui/Avatar/Avatar.module.css";

const act = testingAct as typeof domAct;

const alice = { id: "a", name: "Alice", at_ms: 1754300000000 };
const bob = { id: "b", name: "Bob", at_ms: 1754300080000 };

test("transcript keeps server authors through snapshots, live additions, and edits", async () => {
  const { store, container } = render(
    <ChatContent onStopStreaming={() => undefined} />,
  );
  const chatId = store.getState().chat.current_thread_id;
  const receive = (event: Record<string, unknown>) => {
    const decoded = decodeChatThreadEvent(
      { chat_id: chatId, ...event },
      chatId,
      event.type === "snapshot" ? "snapshot" : "delta",
    );
    if (!decoded) throw new Error("Unexpected invalid event");
    act(() => {
      store.dispatch(applyChatEvent(decoded.envelope));
    });
  };
  receive({
    type: "snapshot",
    seq: "1",
    thread: {
      id: chatId,
      title: "Shared chat",
      mode: "agent",
      model: "test",
      tool_use: "agent",
    },
    runtime: {
      state: "idle",
      paused: false,
      error: null,
      queue_size: 0,
      queued_items: [],
      pause_reasons: [],
    },
    messages: [
      { role: "user", content: "Saved", message_id: "m1", author: alice },
      {
        role: "user",
        content: "Legacy",
        message_id: "m2",
        extra: { author: bob },
      },
      {
        role: "user",
        content: "Unstamped",
        message_id: "m3",
        author: { ...bob, at_ms: Number.MAX_SAFE_INTEGER },
      },
    ],
    background_agents: [],
  });
  expect(await screen.findByText("Alice")).toBeVisible();
  expect(screen.getByText("Legacy")).toBeVisible();
  expect(screen.getByText("Unstamped")).toBeVisible();
  expect(screen.queryByText("Bob")).not.toBeInTheDocument();
  expect(container.querySelectorAll(`.${avatarStyles.person}`)).toHaveLength(1);
  expect(container.querySelector("time")).toHaveAttribute(
    "datetime",
    new Date(alice.at_ms).toISOString(),
  );
  const reply = {
    role: "user",
    content: [{ type: "text", text: "Reply" }],
    message_id: "m4",
    author: bob,
  };
  receive({ type: "message_added", seq: "2", index: 3, message: reply });
  expect(await screen.findByText("Bob")).toBeVisible();
  expect(screen.getByText("Reply")).toBeVisible();
  receive({
    type: "message_updated",
    seq: "3",
    message_id: reply.message_id,
    message: { ...reply, content: "Edited" },
  });
  expect(await screen.findByText("Edited")).toBeVisible();
  expect(screen.getByText("Bob")).toBeVisible();
  expect(container.querySelectorAll(`.${avatarStyles.person}`)).toHaveLength(2);
  expect(container.querySelectorAll("time")[1]).toHaveAttribute(
    "datetime",
    new Date(bob.at_ms).toISOString(),
  );
});
