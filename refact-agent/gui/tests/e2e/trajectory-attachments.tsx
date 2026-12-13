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
import { updateConfig } from "../../src/features/Config/configSlice";
import styles from "./trajectory.module.css";

// Generate a real PNG without any external assets or uploads.
const canvas = document.createElement("canvas");
canvas.width = 960;
canvas.height = 540;
const ctx = canvas.getContext("2d");
if (!ctx) throw new Error("Missing PNG fixture context");
ctx.fillStyle = "midnightblue";
ctx.fillRect(0, 0, canvas.width, canvas.height);
ctx.fillStyle = "white";
ctx.font = "48px sans-serif";
ctx.fillText("Screenshot preview", 60, 120);
const png = Uint8Array.from(atob(canvas.toDataURL().split(",")[1]), (c) =>
  c.charCodeAt(0),
);
const markup = `<b>Plain text only</b>
${"x".repeat(800)}`;
const ready = new Promise<void>((resolve) =>
  window.addEventListener("release", () => resolve(), { once: true }),
);
window.fetch = async (input) => {
  const url = input instanceof Request ? input.url : String(input);
  if (!url.includes("/attachments/")) return Response.json({});
  await ready;
  return new Response(url.endsWith(".png") ? png : markup);
};

function file(name: string, mime: string, bytes: number, hash: string) {
  const path = `attachment-${hash.repeat(64)}.${name.split(".").pop()}`;
  return {
    m_type: "attachment",
    m_content: JSON.stringify({ type: "attachment", path, name, mime, bytes }),
  };
}
const chatId = "attachments";
const store = setUpStore();
store.dispatch(updateConfig({ dev: true }));
store.dispatch(createChatWithId({ id: chatId }));
store.dispatch(
  applyChatEvent({
    chat_id: chatId,
    seq: "1",
    type: "snapshot",
    thread: {
      id: chatId,
      title: "Attachment QA",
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
    background_agents: [],
    messages: [
      {
        role: "assistant",
        message_id: "context",
        content: "Earlier message.\n\n".repeat(32),
      },
      {
        role: "user",
        message_id: "sent",
        author: { id: "me", name: "Sam", at_ms: 1 },
        content: [
          { m_type: "text", m_content: "Review the attached screenshot." },
          file("image.png", "image/png", png.byteLength, "a"),
          file(
            "long-filename-for-plain-text-attachment.html",
            "text/html",
            markup.length,
            "b",
          ),
        ],
      },
      {
        role: "assistant",
        message_id: "tail",
        content: "Reviewing both files.",
      },
    ],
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
