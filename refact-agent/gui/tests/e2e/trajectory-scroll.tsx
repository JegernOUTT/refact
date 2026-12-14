import { createRoot } from "react-dom/client";
import { Provider } from "react-redux";
import { setUpStore } from "../../src/app/store";
import { Theme } from "../../src/components/Theme";
import { ChatContent } from "../../src/components/ChatContent/ChatContent";
import { AbortControllerProvider } from "../../src/contexts/AbortControllers";
import { ChatThreadProvider } from "../../src/features/Chat/Thread";
import {
  applyChatEvent,
  createChatWithId,
} from "../../src/features/Chat/Thread/actions";
import type { ChatMessages } from "../../src/services/refact/types";
import styles from "./trajectory.module.css";

const chatId = "scroll";
const store = setUpStore();
store.dispatch(createChatWithId({ id: chatId }));
const params = new URLSearchParams(location.search);
const messages: ChatMessages = Array.from(
  { length: params.has("evict") ? 2048 : 64 },
  (_, index) => ({
    role: index % 2 ? "assistant" : "user",
    message_id: `row-${index}`,
    content: `Checkpoint ${index}. Verify the build on ${
      index % 2 ? "Linux" : "macOS"
    }.`,
  }),
);
const index = Number(params.get("detail"));
if (index) {
  messages[index] = {
    role: "assistant",
    message_id: `row-${index}`,
    content: "",
    deferred_output: true,
  };
}
if (params.has("regroup")) {
  for (let i = 54; i < 64; i++)
    messages[i] = {
      role: "assistant",
      message_id: `row-${i}`,
      content: `Reviewing phase ${i}.`,
    };
}
if (params.has("deep"))
  messages[53] = {
    role: "assistant",
    message_id: "row-53",
    content: "Deep.\n\n".repeat(140),
  };
const diagram = `${location.origin}/late-diagram.svg`;
const body = Array.from({ length: 72 }, (_, index) =>
  params.has("repeat") && (index < 10 || (index >= 45 && index <= 55))
    ? `Pending ${index % 11}.`
    : `Paragraph ${index}: awaiting test results.`,
).join("\n\n");
messages.push({
  role: "assistant",
  message_id: "tail",
  content: params.has("missing-artifact")
    ? "[Result](refact://artifact/scroll/missing.html)\n\nRunning the suite."
    : params.has("long")
      ? `[![Coverage](${diagram})](${diagram})\n\n${body}`
      : params.has("rewrite")
        ? body
        : "Running the suite.",
});
let seq = 1;
store.dispatch(
  applyChatEvent({
    chat_id: chatId,
    seq: String(seq++),
    type: "snapshot",
    thread: {
      id: chatId,
      title: "Streaming scroll QA",
      model: "test",
      mode: "AGENT",
      tool_use: "agent",
      boost_reasoning: false,
      context_tokens_cap: null,
      include_project_info: true,
      is_title_generated: false,
    },
    runtime: {
      state: "generating",
      paused: false,
      error: null,
      queue_size: 0,
      pause_reasons: [],
      queued_items: [],
    },
    messages,
    background_agents: [],
    ...(params.has("paged") ? { history: { start: 264, revision: "qa" } } : {}),
  }),
);
let nextMessage = messages.length;
window.addEventListener("fold-tool", () => {
  const id = `work-${nextMessage}`;
  store.dispatch(
    applyChatEvent({
      type: "message_added",
      chat_id: chatId,
      seq: String(seq++),
      index: 264 + nextMessage++,
      message: {
        role: "assistant",
        message_id: id,
        content: "",
        tool_calls: [
          {
            index: 0,
            id,
            function: {
              name: "python",
              arguments: JSON.stringify({ description: `Inspect ${id}` }),
            },
          },
        ],
      },
    }),
  );
});
window.addEventListener("regroup", () => {
  for (let i = 0; i < 8; i++)
    store.dispatch(
      applyChatEvent({
        type: "message_added",
        chat_id: chatId,
        seq: String(seq++),
        index: messages.length + i,
        message: {
          role: i % 2 ? "assistant" : "user",
          message_id: `late-${i}`,
          content: `Later turn ${i}.`,
        },
      }),
    );
});
window.addEventListener("revise-archive", () => {
  store.dispatch(
    applyChatEvent({
      chat_id: chatId,
      seq: String(seq++),
      type: "message_updated",
      message_id: "row-61",
      history_revision: "qa-2",
      message: {
        role: "assistant",
        message_id: "row-61",
        content: "New revision",
      },
    }),
  );
});
window.addEventListener("rewrite-prose", () => {
  store.dispatch(
    applyChatEvent({
      chat_id: chatId,
      seq: String(seq++),
      type: "message_updated",
      message_id: "tail",
      message: {
        role: "assistant",
        message_id: "tail",
        content: params.has("repeat")
          ? body
              .split("\n\n")
              .map((line, index) =>
                index >= 45 && index <= 55 ? `Complete ${index % 11}.` : line,
              )
              .join("\n\n")
          : `${"Earlier context.\n\n".repeat(12)}${
              params.has("balanced")
                ? body.split("\n\n").slice(0, 60).join("\n\n")
                : body
            }`,
      },
    }),
  );
});
window.addEventListener("stream", () => {
  const text = `\n\nBatch ${seq} passed.`;
  store.dispatch(
    applyChatEvent({
      chat_id: chatId,
      seq: String(seq++),
      type: "stream_delta",
      message_id: "tail",
      ops: [{ op: "append_content", text }],
    }),
  );
});
const root = document.getElementById("root");
if (!root) throw new Error("Missing test root");
createRoot(root).render(
  <Provider store={store}>
    <Theme>
      <AbortControllerProvider>
        <ChatThreadProvider chatId={chatId}>
          <main className={styles.page}>
            <ChatContent onStopStreaming={() => undefined} />
          </main>
        </ChatThreadProvider>
      </AbortControllerProvider>
    </Theme>
  </Provider>,
);
