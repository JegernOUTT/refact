import { createRoot } from "react-dom/client";
import { Provider } from "react-redux";
import { setUpStore } from "../../src/app/store";
import { ChatContent } from "../../src/components/ChatContent/ChatContent";
import { Theme } from "../../src/components/Theme";
import { AbortControllerProvider } from "../../src/contexts/AbortControllers";
import { ChatThreadProvider } from "../../src/features/Chat/Thread";
import {
  applyChatEvent,
  createChatWithId,
} from "../../src/features/Chat/Thread/actions";
import type { ChatMessages } from "../../src/services/refact/types";
import styles from "./trajectory.module.css";

const chatId = "large";
const store = setUpStore();
const scenario = new URLSearchParams(location.search).get("case");
const messages: ChatMessages = [];
const paragraphs = Array.from(
  { length: 256 },
  (_, i) =>
    `**Section ${i}** ${"Paragraph text with some line breaks. ".repeat(12)}`,
).join("\n\n");
const token = "x".repeat(8192);

const opening = scenario === "opening" || scenario === "tall";
if (opening) {
  messages.push({
    role: "assistant",
    message_id: "latest",
    content:
      (scenario === "tall" ? "Detailed paragraph.\n\n".repeat(60) : "") +
      "Latest report",
  });
} else if (scenario === "clipped") {
  messages.push({
    role: "user",
    message_id: "clipped",
    content: "Some text here.\n\n".repeat(100) + "MatchClipped",
  });
} else if (scenario === "matches") {
  messages.push({
    role: "user",
    message_id: "matches",
    content: [
      `${"A long line of prose. ".repeat(1200)}MatchInProse`,
      "```\n" + "code\n".repeat(500) + token + " MatchInCode\n```",
    ].join("\n\n"),
  });
} else if (scenario === "user") {
  messages.push({
    role: "user",
    message_id: "request",
    author: { id: "sam", name: "Sam", at_ms: Date.now() },
    content: `Request start\n\n${paragraphs}\n\n${token}\n\nRequest end`,
  });
} else if (scenario === "assistant") {
  const table = [
    "|Column".repeat(20) + "|",
    "|---".repeat(20) + "|",
    ...Array.from(
      { length: 40 },
      (_, i) => "|Cell".repeat(19) + `|EndOfRow${i}|`,
    ),
  ].join("\n");
  const code = `${"const value = 42;\n".repeat(3000)}// ${token} END`;
  messages.push({
    role: "assistant",
    message_id: "report",
    content: [
      "# Report start",
      paragraphs,
      token,
      "`" + token + "`",
      table,
      "```ts\n" + code + "\n```",
      "Report end",
    ].join("\n\n"),
  });
} else {
  messages.push(
    scenario === "positional"
      ? { role: "plain_text", content: "", deferred_history_row: true }
      : {
          role: "assistant",
          message_id: "detail",
          content: "",
          deferred_output: true,
        },
  );
  for (let i = 0; i < 100; i++) {
    messages.push({
      role: "user",
      message_id: `row-${i}`,
      content: `Recent turn ${i}`,
    });
  }
}

store.dispatch(createChatWithId({ id: chatId }));
store.dispatch(
  applyChatEvent({
    chat_id: chatId,
    seq: "1",
    type: "snapshot",
    thread: {
      id: chatId,
      title: "Large messages",
      model: "test",
      mode: "AGENT",
      tool_use: "agent",
      boost_reasoning: false,
      context_tokens_cap: null,
      include_project_info: true,
      is_title_generated: false,
    },
    runtime: {
      state: "idle",
      paused: false,
      error: null,
      queue_size: 0,
      pause_reasons: [],
      queued_items: [],
    },
    history: { start: opening ? 12133 : 0, revision: "original" },
    messages,
    background_agents: [],
  }),
);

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
