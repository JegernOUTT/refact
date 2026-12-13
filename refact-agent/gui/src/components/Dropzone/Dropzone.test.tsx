import { fireEvent, waitFor } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { describe, expect, it, vi } from "vitest";

import {
  ChatThreadProvider,
  createChatWithId,
  selectThreadTextFilesById,
} from "../../features/Chat/Thread";
import { setBackendStatus } from "../../features/Connection";
import { createDefaultChatState, render } from "../../utils/test-utils";
import { goodCaps, server } from "../../utils/mockServer";
import { DropzoneProvider } from "./Dropzone";

describe("DropzoneProvider", () => {
  it("accepts an arbitrary binary without reading it as text", async () => {
    server.use(
      http.get("*/v1/ping", () => HttpResponse.text("pong")),
      goodCaps,
      http.get("*/v1/chat-modes", () =>
        HttpResponse.json({ modes: [], errors: [] }),
      ),
    );
    const readAsText = vi.spyOn(FileReader.prototype, "readAsText");
    const file = new File([new Uint8Array([0, 1, 2])], "payload.bin", {
      type: "application/octet-stream",
    });
    const { container, store } = render(
      <ChatThreadProvider chatId="drop-chat">
        <DropzoneProvider>
          <div>Drop files</div>
        </DropzoneProvider>
      </ChatThreadProvider>,
      {
        preloadedState: {
          chat: {
            current_thread_id: "drop-chat",
            open_thread_ids: ["drop-chat"],
            threads: {},
            system_prompt: {},
            tool_use: "explore",
            sse_refresh_requested: null,
            stream_version: 0,
          },
          config: { host: "web", themeProps: {}, lspPort: 8001 },
        },
      },
    );
    store.dispatch(createChatWithId({ id: "drop-chat", title: "Drop chat" }));
    store.dispatch(setBackendStatus({ status: "online" }));

    const dropzone = container.querySelector('[role="presentation"]');
    expect(dropzone).not.toBeNull();
    if (!dropzone) throw new Error("Expected dropzone root");
    fireEvent.drop(dropzone, {
      dataTransfer: {
        files: [file],
        items: [{ kind: "file", type: file.type, getAsFile: () => file }],
        types: ["Files"],
      },
    });

    await waitFor(() => {
      expect(
        store.getState().chat.threads["drop-chat"]?.attached_files,
      ).toEqual([
        {
          id: expect.any(String) as unknown,
          name: "payload.bin",
          bytes: 3,
          mime: "application/octet-stream",
        },
      ]);
    });
    expect(readAsText).not.toHaveBeenCalled();
  });

  it("keeps Buddy companion chats text-only", async () => {
    server.use(
      http.get("*/v1/ping", () => HttpResponse.text("pong")),
      goodCaps,
      http.get("*/v1/chat-modes", () =>
        HttpResponse.json({ modes: [], errors: [] }),
      ),
    );
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    chat.threads[chatId].thread = {
      ...chat.threads[chatId].thread,
      buddy_meta: {
        is_buddy_chat: true,
        buddy_chat_kind: "companion",
        workflow_id: null,
        source_chat_id: "source-chat",
      },
    };
    const file = new File(["notes"], "notes.txt", { type: "text/plain" });
    const { container, store } = render(
      <ChatThreadProvider chatId={chatId}>
        <DropzoneProvider>
          <div>Drop files</div>
        </DropzoneProvider>
      </ChatThreadProvider>,
      {
        preloadedState: {
          chat,
          config: { host: "web", themeProps: {}, lspPort: 8001 },
        },
      },
    );
    store.dispatch(setBackendStatus({ status: "online" }));

    const dropzone = container.querySelector('[role="presentation"]');
    if (!dropzone) throw new Error("Expected dropzone root");
    fireEvent.drop(dropzone, {
      dataTransfer: {
        files: [file],
        items: [{ kind: "file", type: file.type, getAsFile: () => file }],
        types: ["Files"],
      },
    });

    await waitFor(() => {
      expect(store.getState().error.message).toBe(
        "Buddy accepts text messages only",
      );
    });
    expect(selectThreadTextFilesById(store.getState(), chatId)).toEqual([]);
  });
});
