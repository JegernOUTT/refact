import { createRoot } from "react-dom/client";
import { Provider } from "react-redux";
import { setUpStore } from "../../src/app/store";
import { Chat } from "../../src/components/Chat/Chat";
import { Theme } from "../../src/components/Theme";
import { AbortControllerProvider } from "../../src/contexts/AbortControllers";
import { ChatThreadProvider } from "../../src/features/Chat/Thread";
import {
  applyChatEvent,
  createChatWithId,
} from "../../src/features/Chat/Thread/actions";
import { setThemeMode } from "../../src/features/Config/configSlice";
import styles from "./trajectory-selection.module.css";

window.fetch = () => Promise.resolve(Response.json({ users: [], links: [] }));
const store = setUpStore();
const padding =
  location.search === "?scroll" ? "More context here.\n\n".repeat(32) : "";
store.dispatch(setThemeMode("dark"));
for (const id of ["alpha", "beta", "gamma"]) {
  store.dispatch(createChatWithId({ id }));
  store.dispatch(
    applyChatEvent({
      chat_id: id,
      seq: "1",
      type: "snapshot",
      thread: {
        id,
        title: `Chat ${id}`,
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
      messages:
        location.search === "?empty"
          ? []
          : [
              {
                role: "user",
                message_id: "prompt",
                content: `Prompt in ${id}`,
              },
              {
                role: "assistant",
                message_id: "answer",
                content: `${padding}Answer in ${id}\n\n\`\`\`\nheader\n    line one\n  line two\n\`\`\``,
              },
            ],
    }),
  );
}
const root = document.getElementById("root");
if (!root) throw new Error("Missing test root");
const app = createRoot(root);
function render(right: string) {
  app.render(
    <Provider store={store}>
      <Theme>
        <AbortControllerProvider>
          <main className={styles.panes}>
            {["alpha", right].map((id, i) => (
              <section key={i} aria-label={id}>
                <ChatThreadProvider chatId={id}>
                  <Chat
                    host="web"
                    tabbed={false}
                    unCalledTools={false}
                    backFromChat={() => undefined}
                    maybeSendToSidebar={undefined}
                  />
                </ChatThreadProvider>
              </section>
            ))}
          </main>
        </AbortControllerProvider>
      </Theme>
    </Provider>,
  );
}
render("beta");
window.addEventListener("switch-chat", () => render("gamma"));
