import { Provider } from "react-redux";
import { act as testingAct, renderHook, waitFor } from "@testing-library/react";
import type { act as domAct } from "react-dom/test-utils";
import { afterEach, describe, expect, test, vi } from "vitest";
import { setUpStore } from "../../app/store";
import { createDefaultChatState } from "../../utils/test-utils";
import { createDraftAttachment } from "../../utils/attachmentFiles";
import { ChatThreadProvider } from "../../features/Chat/Thread/ChatThreadContext";
import {
  useHistoryEditDraft,
  useHistoryEditDraftState,
} from "../Chat/useHistoryEditDraft";
import type { ChatAttachment } from "../../services/refact/types";
import { sendChatCommand } from "../../services/refact/chatCommands";

vi.hoisted(() => vi.resetModules());
vi.mock("../../hooks/useCapsForToolUse", () => ({
  useCapsForToolUse: () => ({ isMultimodalitySupportedForCurrentModel: true }),
}));
vi.mock("../../services/refact/chatCommands", async (importOriginal) => ({
  ...(await importOriginal<
    typeof import("../../services/refact/chatCommands")
  >()),
  sendChatCommand: vi.fn(() => Promise.resolve()),
}));
const act = testingAct as typeof domAct;
const image = {
  type: "attachment" as const,
  name: "original.bin",
  mime: "",
  bytes: 32,
  path: `attachment-${"b".repeat(64)}.bin`,
  edited: {
    name: "crop.png",
    mime: "image/png",
    bytes: 16,
    path: `attachment-${"d".repeat(64)}.png`,
  },
};
const message = {
  type: "attachment" as const,
  name: "message.txt",
  mime: "text/plain",
  bytes: 65_000,
  path: `attachment-${"c".repeat(64)}.txt`,
};
function startEdit(files: ChatAttachment[], deferred = false) {
  vi.stubGlobal(
    "fetch",
    vi.fn<typeof fetch>(() =>
      Promise.reject(new Error("Unexpected network request")),
    ),
  );
  const chat = createDefaultChatState();
  const id = chat.current_thread_id;
  const runtime = chat.threads[id];
  runtime.settings_baseline = "complete";
  runtime.settings_revision = "revision";
  runtime.thread.model = "provider/model";
  const content = files.map((file) => ({
    m_type: "attachment",
    m_content: JSON.stringify(file),
  }));
  runtime.thread.messages = [
    {
      role: "user",
      message_id: "target",
      content: deferred ? "" : content,
      deferred_output: deferred,
    },
  ];
  const store = setUpStore({
    chat,
    config: {
      host: "web",
      lspUrl: "http://engine.test",
      lspPort: 0,
      themeProps: {},
    },
  });
  const view = renderHook(
    () => useHistoryEditDraft(id, useHistoryEditDraftState()),
    {
      wrapper: ({ children }) => (
        <Provider store={store}>
          <ChatThreadProvider chatId={id}>{children}</ChatThreadProvider>
        </Provider>
      ),
    },
  );
  act(() => {
    view.result.current.onEditMessage?.(
      "target",
      deferred ? content : undefined,
    );
  });
  return view;
}
afterEach(() => {
  vi.clearAllMocks();
  vi.unstubAllGlobals();
});
describe("attachment-backed history edits", () => {
  test("keeps originals and derivatives, never reusing historical upload consent", async () => {
    const view = startEdit([
      { ...image, upload_model: "old/provider" },
      { ...message, as_message: true },
    ]);
    expect(view.result.current.attachments.edit?.storedFiles).toEqual([
      image,
      { ...message, as_message: true },
    ]);
    act(() => {
      view.result.current.composer?.onSubmit();
    });
    await waitFor(() => expect(sendChatCommand).toHaveBeenCalledOnce());
    expect(vi.mocked(sendChatCommand).mock.calls[0][3]).toMatchObject({
      type: "retry_from_index",
      content: "",
      attachments: [image, { ...message, as_message: true }],
    });
    expect(vi.mocked(sendChatCommand).mock.calls[0][3]).not.toHaveProperty(
      "attachments.0.upload_model",
    );
    expect(fetch).not.toHaveBeenCalled();
  });
  test("editing on an inline route preserves a prior links-only decision", async () => {
    const view = startEdit([{ ...image, link_only: true }]);
    act(() => view.result.current.composer?.onSubmit());
    await waitFor(() => expect(sendChatCommand).toHaveBeenCalledOnce());
    expect(vi.mocked(sendChatCommand).mock.calls[0][3]).toMatchObject({
      attachments: [{ ...image, link_only: true }],
    });
  });
  test("fresh approval applies only to supported files and new text preserves the old message as a link", async () => {
    const view = startEdit([
      { ...image, link_only: true },
      { ...message, as_message: true },
    ]);
    act(() => {
      view.result.current.composer?.onChange("Replacement");
    });
    act(() => {
      view.result.current.composer?.onSubmit({
        upload_model: "provider/model",
      });
    });
    await waitFor(() => expect(sendChatCommand).toHaveBeenCalledOnce());
    expect(vi.mocked(sendChatCommand).mock.calls[0][3]).toMatchObject({
      content: "Replacement",
      attachments: [
        { ...image, upload_model: "provider/model" },
        { ...message, link_only: true },
      ],
    });
    expect(vi.mocked(sendChatCommand).mock.calls[0][3]).not.toHaveProperty(
      "attachments.0.link_only",
    );
    expect(vi.mocked(sendChatCommand).mock.calls[0][3]).not.toHaveProperty(
      "attachments.1.as_message",
    );
  });
  test("loads long text only on request and sends the edited version as the only message", async () => {
    const view = startEdit([{ ...message, as_message: true }]);
    const content = "old" + "x".repeat(message.bytes - 3);
    const edited = "new" + content.slice(3);
    const path = `attachment-${"e".repeat(64)}.txt`;
    expect(fetch).not.toHaveBeenCalled();
    vi.mocked(fetch).mockResolvedValueOnce(
      new Response(content, {
        headers: { "content-length": String(content.length) },
      }),
    );
    act(() => view.result.current.composer?.onLoadOriginal?.());
    await waitFor(() =>
      expect(view.result.current.composer?.value).toBe(content),
    );
    expect(view.result.current.attachments.edit?.storedFiles).toEqual([]);
    expect(vi.mocked(fetch).mock.calls[0][0]).toContain(
      `/attachments/${message.path}`,
    );
    act(() => view.result.current.composer?.onChange(edited));
    vi.mocked(fetch).mockResolvedValueOnce(Response.json({ ...message, path }));
    act(() => view.result.current.composer?.onSubmit());
    await waitFor(() => expect(sendChatCommand).toHaveBeenCalledOnce());
    const blob = vi.mocked(fetch).mock.calls[1][1]?.body as Blob;
    expect(
      await new Promise((resolve, reject) => {
        const reader = new FileReader();
        reader.onload = () => resolve(reader.result);
        reader.onerror = reject;
        reader.readAsText(blob);
      }),
    ).toBe(edited);
    expect(vi.mocked(sendChatCommand).mock.calls[0][3]).toMatchObject({
      content: "",
      attachments: [{ ...message, path, as_message: true }],
    });
  });

  test("can resubmit a full tray with archived message and generated context", async () => {
    const files: ChatAttachment[] = [
      ...Array.from({ length: 50 }, () => image),
      {
        ...message,
        name: "composer-context.md",
        mime: "text/markdown",
        as_context: true,
      },
      { ...message, as_message: true },
    ];
    const view = startEdit(files);
    act(() => view.result.current.composer?.onSubmit());
    await waitFor(() => expect(sendChatCommand).toHaveBeenCalledOnce());
    expect(vi.mocked(sendChatCommand).mock.calls[0][3]).toMatchObject({
      content: "",
      attachments: files,
    });
    expect(fetch).not.toHaveBeenCalled();
  });
  test("explains how to replace an archived message without dropping a full tray", async () => {
    const files = Array.from({ length: 50 }, () => image);
    const view = startEdit([...files, { ...message, as_message: true }]);
    act(() => view.result.current.composer?.onChange("Replacement"));
    expect(view.result.current.composer?.blockReason).toMatch(
      /original message.*link/i,
    );
    act(() => view.result.current.composer?.onSubmit());
    expect(sendChatCommand).not.toHaveBeenCalled();
    expect(view.result.current.composer?.value).toBe("Replacement");
    act(() => view.result.current.attachments.edit?.removeStoredFile?.(50));
    expect(view.result.current.composer?.blockReason).toBeUndefined();
    act(() => view.result.current.composer?.onSubmit());
    await waitFor(() => expect(sendChatCommand).toHaveBeenCalledOnce());
    expect(vi.mocked(sendChatCommand).mock.calls[0][3]).toMatchObject({
      content: "Replacement",
      attachments: files,
    });
    expect(fetch).not.toHaveBeenCalled();
  });
  test("preserves file descriptors from a fetched deferred row", () => {
    const view = startEdit([image], true);
    expect(view.result.current.attachments.edit?.storedFiles).toEqual([image]);
  });
  test("caps combined existing/new files before staging and allows removing a stored file", async () => {
    const view = startEdit(Array.from({ length: 50 }, () => image));
    act(
      () =>
        view.result.current.attachments.edit?.insertFile?.(
          createDraftAttachment(new File(["x"], "new.txt")),
        ),
    );
    act(() => {
      view.result.current.composer?.onSubmit();
    });
    await waitFor(() =>
      expect(view.result.current.composer?.error).toContain("at most 50"),
    );
    expect(sendChatCommand).not.toHaveBeenCalled();
    expect(fetch).not.toHaveBeenCalled();
    act(() => view.result.current.attachments.edit?.removeStoredFile?.(0));
    expect(view.result.current.attachments.edit?.storedFiles).toHaveLength(49);
  });
});
