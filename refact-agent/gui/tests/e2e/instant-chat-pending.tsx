import { startEventBus } from "../../src/services/refact/eventBus/store";
import { useSubmissionReceiptSubscriptions } from "../../src/features/Chat/PendingSubmission/usePendingSubmissions";
import { createRoot } from "react-dom/client";
import { Provider } from "react-redux";
import { setUpStore } from "../../src/app/store";
import { Chat } from "../../src/components/Chat/Chat";
import { Theme } from "../../src/components/Theme";
import { AbortControllerProvider } from "../../src/contexts/AbortControllers";
import { createChatWithId } from "../../src/features/Chat/Thread";
import { updateChatMetaById } from "../../src/features/History/historySlice";
import {
  selectCommandAckByThreadAndId,
  selectMessagesById,
  selectRuntimeById,
} from "../../src/features/Chat/Thread/selectors";
import { useAllChatsSubscription } from "../../src/hooks/useAllChatsSubscription";
import "../../src/lib/render/web.css";

const params = new URLSearchParams(window.location.search);
const engine = new URL(params.get("engine") ?? "");
const chatId = params.get("chatId");
if (
  engine.protocol !== "http:" ||
  engine.hostname !== "127.0.0.1" ||
  !engine.port ||
  engine.port === "8001" ||
  !chatId
) {
  throw new Error("Expected an isolated loopback engine and chat ID");
}

const store = setUpStore({
  config: {
    host: "web",
    lspUrl: engine.origin,
    lspPort: Number(engine.port),
    apiKey: null,
    themeProps: { appearance: "light" },
  },
});
store.dispatch(startEventBus());
const fresh = params.get("fresh") === "true";
store.dispatch(
  createChatWithId({ id: chatId, model: "gpt-4o", locallyCreated: fresh }),
);
if (!fresh)
  store.dispatch(updateChatMetaById({ id: chatId, session_state: "idle" }));

const readChat = (requestId: string | null = null) => {
  const state = store.getState();
  const runtime = selectRuntimeById(state, chatId);
  return {
    revision: runtime?.settings_revision,
    snapshotReceived: runtime?.snapshot_received,
    messages: selectMessagesById(state, chatId),
    ack: selectCommandAckByThreadAndId(state, chatId, requestId),
  };
};

declare global {
  interface Window {
    readInstantChatFixture: typeof readChat;
  }
}
window.readInstantChatFixture = readChat;

function StandaloneChat() {
  useAllChatsSubscription();
  useSubmissionReceiptSubscriptions();
  return (
    <Chat
      host="web"
      tabbed={false}
      backFromChat={() => undefined}
      maybeSendToSidebar={undefined}
      unCalledTools={false}
    />
  );
}

const root = document.getElementById("root");
if (!root) throw new Error("Instant Chat fixture root is missing");
createRoot(root).render(
  <Provider store={store}>
    <Theme>
      <AbortControllerProvider>
        <StandaloneChat />
      </AbortControllerProvider>
    </Theme>
  </Provider>,
);
