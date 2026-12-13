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
import layout from "./trajectory-scale.module.css";

const store = setUpStore();
const size = 100096;
const limit = 256;
const params = new URLSearchParams(location.search);
const ids = ["left", "right"];
const resident = params.has("resident") ? 4096 : limit;
function rows(id: string, first: number, last: number): ChatMessages {
  const values: ChatMessages = [];
  for (let i = first; i < last; i++) {
    const n = i % 32;
    const message_id = `${id}-${i}`;
    const callId = `step-${i - (n % 2)}`;
    if (n === 0)
      values.push({
        role: "user",
        message_id,
        content: `${id} request ${i}`,
        author: { id, name: id, at_ms: 1700000000000 + i * 100 },
      });
    else if (n === 1 || n === 30)
      values.push({
        role: "event",
        message_id,
        source: "context",
        subkind: "system_notice",
        content: `Context for ${id} ${i}`,
      });
    else if (n === 31)
      values.push({
        role: "assistant",
        message_id,
        content: `${id} report ${i}`,
        finish_reason: last >= size && i === last - 1 ? undefined : "stop",
      });
    else if (n % 2 === 0)
      values.push({
        role: "assistant",
        message_id,
        content: "",
        tool_calls: [
          {
            id: callId,
            index: 0,
            started_at_ms: 1700000000000 + i * 100,
            completed_at_ms: 1700000000000 + i * 100 + 84,
            function: {
              name: "python",
              arguments: JSON.stringify({
                description: `Check ${id} file ${i}`,
                code: `print(${i})`,
              }),
            },
          },
        ],
      });
    else
      values.push({
        role: "tool",
        message_id,
        tool_call_id: callId,
        content: `${id} result ${i}`,
      });
  }
  return values;
}
window.fetch = async (input) => {
  const url = new URL(
    input instanceof Request ? input.url : String(input),
    location.href,
  );
  const match = /\/chats\/(left|right)\/history$/.exec(url.pathname);
  if (!match) return Response.json({});
  const before = Number(url.searchParams.get("before"));
  const start = Math.max(0, before - limit);
  document.body.dataset[match[1]] = String(before);
  return Response.json({
    start,
    revision: "v1",
    messages: rows(match[1], start, before),
  });
};
performance.mark("scale-start");
for (const id of ids) {
  store.dispatch(createChatWithId({ id }));
  let seq = 0;
  const snapshot = (messages: ChatMessages) =>
    applyChatEvent({
      chat_id: id,
      seq: String(++seq),
      type: "snapshot",
      background_agents: [],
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
      history: { start: size - resident, revision: "v1" },
      messages,
    });
  store.dispatch(snapshot(rows(id, size - resident, size)));
  if (id === "left") {
    window.addEventListener("scale-snapshot", () => {
      // Replace every object, keep the run IDs, and move paragraphs across
      // the held run while appending a new turn at the live end.
      const messages = rows(id, size - resident, size + 32);
      const above = messages[resident - 33];
      const below = messages[resident - 1];
      if (above.role !== "assistant" || below.role !== "assistant")
        throw new Error("Expected reports bracketing the last run");
      const extra = "\n\nExternal revision".repeat(6);
      above.content = `Above ${seq}` + (seq % 2 ? extra : "");
      below.content = `Below ${seq}` + (seq % 2 ? "" : extra);
      store.dispatch(snapshot(messages));
    });
  }
  const stream = () =>
    store.dispatch(
      applyChatEvent({
        chat_id: id,
        seq: String(++seq),
        type: "stream_delta",
        message_id: `${id}-${size - 1}`,
        ops: [{ op: "append_content", text: `\n\n${id} update ${seq}` }],
      }),
    );
  window.addEventListener("scale-stream", stream);
  window.addEventListener(`scale-stream-${id}`, stream);
}
const root = document.getElementById("root");
if (!root) throw new Error("Missing root");
createRoot(root).render(
  <Provider store={store}>
    <Theme>
      <AbortControllerProvider>
        <main className={`${styles.page} ${layout.split}`}>
          {ids.map((id) => (
            <section key={id} aria-label={id}>
              <ChatThreadProvider chatId={id}>
                <ChatContent onStopStreaming={() => undefined} />
              </ChatThreadProvider>
            </section>
          ))}
        </main>
      </AbortControllerProvider>
    </Theme>
  </Provider>,
);
