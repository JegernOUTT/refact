import { fireEvent, screen, waitFor } from "@testing-library/react";
import { act } from "react-dom/test-utils";
import { afterEach, describe, expect, it } from "vitest";

import { setUpStore } from "../app/store";
import { InnerApp } from "../features/App";
import { applyChatEvent, createChatWithId } from "../features/Chat/Thread";
import { setBackendStatus } from "../features/Connection";
import { ideSwitchToThread } from "../hooks/useEventBusForIDE";
import {
  setProjectStorageNamespace,
  setProjectStorageNamespaceFromProjectInfo,
} from "../utils/chatUiPersistence";
import {
  chatLinks,
  chatSessionAbort,
  chatSessionCommand,
  emptyTasks,
  goodTools,
  noCommandPreview,
  noCompletions,
  server,
} from "../utils/mockServer";
import { render } from "../utils/test-utils";
import { appBus } from "./appBusFixture";
import { chatSnapshot } from "./chatBusFixture";

const CHAT_ID = "chat-42";
const ROOT = "/tmp/refact-test";

afterEach(() => {
  localStorage.clear();
  sessionStorage.clear();
  setProjectStorageNamespace(undefined);
});

describe.each(["vscode", "jetbrains"] as const)(
  "ide/switchToThread on %s",
  (host) => {
    it("keeps an unsent edit when the chat is already shown", async () => {
      server.use(
        goodTools,
        chatLinks,
        chatSessionCommand,
        chatSessionAbort,
        emptyTasks,
        noCommandPreview,
        noCompletions,
      );
      setProjectStorageNamespaceFromProjectInfo({
        workspaceRoots: [ROOT],
        projectName: "refact-test",
      });
      const store = setUpStore({
        config: { host, lspPort: 8001, apiKey: "test", themeProps: {} },
        current_project: { name: "refact-test", workspaceRoots: [ROOT] },
        pages: [{ name: "history" }, { name: "chat" }],
      });
      store.dispatch(setBackendStatus({ status: "online" }));
      store.dispatch(createChatWithId({ id: CHAT_ID, mode: "agent" }));
      appBus({ roots: [ROOT] }).start(store);
      const { user } = render(<InnerApp />, { store });
      await screen.findByTestId("chat-form-textarea");
      await waitFor(() =>
        expect(store.getState().sidebar.sections.workspace.status).toBe(
          "ready",
        ),
      );
      act(() => {
        store.dispatch(
          applyChatEvent({
            ...chatSnapshot(CHAT_ID),
            messages: [{ role: "user", content: "hello", message_id: "m1" }],
          }),
        );
      });

      await user.click(
        await screen.findByRole("button", { name: "Message actions" }),
      );
      await user.click(screen.getByRole("button", { name: "Edit message" }));
      fireEvent.change(screen.getByTestId("chat-form-textarea"), {
        target: { value: "a long rewrite" },
      });

      act(() => {
        window.dispatchEvent(
          new MessageEvent("message", {
            data: ideSwitchToThread({ chatId: CHAT_ID }),
          }),
        );
      });

      expect(await screen.findByTestId("chat-form-textarea")).toHaveValue(
        "a long rewrite",
      );
      expect(
        screen.getByText("Editing a previous message"),
      ).toBeInTheDocument();
    });
  },
);
