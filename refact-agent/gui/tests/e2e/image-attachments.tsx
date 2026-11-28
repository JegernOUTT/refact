import type { setUpStore } from "../../src/app/store";
import {
  applyChatEvent,
  observeChatSettingsHeader,
  setChatModel,
} from "../../src/features/Chat/Thread/actions";

const retry = new URLSearchParams(location.search).get("retry");
history.replaceState(null, "", "?route=chat-dnd&toolbar_alignment=1&unsplit=1");
await import("./route-showcase");
const store = (
  window as unknown as {
    __toolbarAlignmentStore: ReturnType<typeof setUpStore>;
  }
).__toolbarAlignmentStore;
const chatId = "showcase-chat";
if (retry) {
  store.dispatch(
    observeChatSettingsHeader({
      chatId,
      supported: true,
      revision: "image-attachment-test",
      thread: {
        id: chatId,
        title: "First chat",
        model: "openai_codex_personal/gpt-5.5",
        mode: "agent",
        tool_use: "agent",
        is_title_generated: false,
        context_tokens_cap: null,
        include_project_info: true,
        auto_approve_editing_tools: false,
        auto_approve_dangerous_commands: false,
      },
    }),
  );
  store.dispatch(
    applyChatEvent({
      chat_id: chatId,
      seq: "2",
      type: "message_added",
      index: 0,
      message: {
        role: "user",
        message_id: "edit-with-paste",
        content:
          retry === "image-only"
            ? [
                {
                  type: "image_url",
                  image_url: {
                    url: "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jF8sAAAAASUVORK5CYII=",
                  },
                },
              ]
            : "before OLD after",
      },
    }),
  );
} else {
  store.dispatch(
    setChatModel({ chatId, model: "openai_codex_personal/gpt-5.5" }),
  );
}
