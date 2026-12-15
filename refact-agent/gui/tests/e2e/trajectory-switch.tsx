import { useState } from "react";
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

const params = new URLSearchParams(location.search);
const store = setUpStore();
const stress = params.has("stress");
const count = stress ? 1024 : 80;

function richTurn(i: number): ChatMessages[number] {
  const message_id = `row-${i}`;
  if (i % 2 === 0)
    return {
      role: "user",
      message_id,
      content: `Request ${i}: compare these results.\n\n${"Which tests should we rerun? ".repeat(
        1 + (i % 7),
      )}`,
    };
  if (i % 6 === 1)
    return {
      role: "assistant",
      message_id,
      content: "",
      deferred_output: true,
    };
  const blocks = [
    '```svg\n<svg viewBox="0 0 260 40" xmlns="http://www.w3.org/2000/svg"><title>Trend</title><path d="M0 38L110 10L160 28L260 4" stroke="currentColor" fill="none"/></svg>\n```',
    "```ts\n" +
      `const sample = ${i};\n` +
      "check(sample);\n".repeat(1 + (i % 9)) +
      "```",
    "```mermaid\nflowchart LR\n  Build --> Test --> Report\n```",
    "```html\n" +
      `<section><strong>Report ${i}</strong><p>${"Passed. ".repeat(
        4 + (i % 21),
      )}</p></section>\n` +
      "```",
  ];
  const block =
    i === count - 5
      ? blocks.join("\n\n")
      : blocks[Math.floor(i / 2) % blocks.length];
  return {
    role: "assistant",
    message_id,
    content: `## Results ${i}\n\n[Details](https://example.org/results/${i})\n\n${block}\n\nSummary ${i}.`,
  };
}

let sequence = 1;
for (const id of ["A", "B", "C"]) {
  store.dispatch(createChatWithId({ id }));
  const messages: ChatMessages =
    stress && id === "A"
      ? Array.from({ length: count }, (_, i) =>
          i === count - 1
            ? {
                role: "assistant",
                message_id: `row-${i}`,
                content: "Live report.",
              }
            : richTurn(i),
        )
      : Array.from({ length: 80 }, (_, i) => ({
          // Intentionally overlap row ids across threads.
          role: i % 2 ? "assistant" : "user",
          message_id: `row-${i}`,
          content:
            params.has("deep") && i === 41
              ? "Deep paragraph.\n\n".repeat(200)
              : `${id} turn ${i}.`,
        }));
  store.dispatch(
    applyChatEvent({
      chat_id: id,
      seq: "1",
      type: "snapshot",
      thread: {
        id,
        title: id,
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
      ...(id === "A" && (stress || params.has("archive"))
        ? { history: { start: stress ? 0 : 264, revision: "r" } }
        : {}),
    }),
  );
}

function Pane({ id }: { id: string }) {
  return (
    <ChatThreadProvider chatId={id}>
      <main
        data-testid={id}
        className={styles.page}
        style={{ flex: 1, height: "calc(100dvh - 40px)" }}
      >
        <ChatContent onStopStreaming={() => undefined} />
      </main>
    </ChatThreadProvider>
  );
}

function Switcher() {
  const [current, setCurrent] = useState("A");
  return (
    <>
      <nav>
        {["A", "B"].map((id) => (
          <button key={id} onClick={() => setCurrent(id)}>
            {id}
          </button>
        ))}
        <button
          onClick={() =>
            store.dispatch(
              applyChatEvent({
                type: "message_updated",
                chat_id: "A",
                seq: String(++sequence),
                message_id: "row-0",
                message: {
                  role: "user",
                  message_id: "row-0",
                  content: "Revised",
                },
                history_revision: "changed",
              }),
            )
          }
        >
          Revise
        </button>
        <button
          onClick={() =>
            store.dispatch(
              applyChatEvent({
                type: "stream_delta",
                chat_id: "A",
                seq: String(++sequence),
                message_id: `row-${count - 1}`,
                ops: [
                  {
                    op: "append_content",
                    text: stress
                      ? `\n\nUpdate ${sequence}.`
                      : "\n\nContinued.".repeat(params.has("live") ? 1 : 50),
                  },
                ],
              }),
            )
          }
        >
          Stream
        </button>
      </nav>
      <div style={{ display: "flex" }}>
        <Pane key={params.has("reuse") ? "same-pane" : current} id={current} />
        {params.has("split") && <Pane id="C" />}
      </div>
    </>
  );
}

const root = document.getElementById("root");
if (!root) throw new Error("Missing root");
createRoot(root).render(
  <Provider store={store}>
    <Theme>
      <AbortControllerProvider>
        <Switcher />
      </AbortControllerProvider>
    </Theme>
  </Provider>,
);
