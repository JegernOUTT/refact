import React from "react";
import { act } from "react-dom/test-utils";
import { renderHook, waitFor } from "@testing-library/react";
import { Provider } from "react-redux";
import { afterEach, describe, expect, it, vi } from "vitest";

import { STUB_CAPS_RESPONSE } from "../__fixtures__/caps";
import { catalogEventBus } from "../__fixtures__/catalogEventBus";
import { setUpStore, type AppStore } from "../app/store";
import { ChatThreadProvider } from "../features/Chat/Thread";
import { updateConfig } from "../features/Config/configSlice";
import { setBackendStatus } from "../features/Connection";
import { startEventBus, stopEventBus } from "../services/refact/eventBus/store";
import { draftAttachmentFiles } from "../utils/attachmentFiles";
import { useAttachedImages } from "./useAttachedImages";
import { createDefaultChatState } from "../utils/test-utils";

describe("useAttachedImages", () => {
  const stores: AppStore[] = [];
  afterEach(() => {
    for (const store of stores.splice(0)) store.dispatch(stopEventBus());
  });

  it("stores scoped descriptors without reading image bytes into the store", () => {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const store = setUpStore({
      chat,
      config: { host: "web", themeProps: {}, lspPort: 8001 },
    });
    const readAsDataURL = vi.spyOn(FileReader.prototype, "readAsDataURL");
    const wrapper = ({ children }: React.PropsWithChildren) => (
      <Provider store={store}>
        <ChatThreadProvider chatId={chatId}>{children}</ChatThreadProvider>
      </Provider>
    );
    const { result } = renderHook(() => useAttachedImages(), { wrapper });
    const image = new File(["PNG"], "photo.png", { type: "image/png" });
    const stale = result.current.processFiles;
    act(() => {
      store.dispatch(updateConfig({ lspPort: 8002 }));
    });
    act(() => {
      store.dispatch(updateConfig({ lspPort: 8001 }));
    });
    act(() => stale([image]));
    expect(result.current.files).toEqual([]);
    act(() => result.current.processFiles([image]));
    expect(result.current.files).toEqual([
      {
        id: expect.any(String) as unknown,
        name: "photo.png",
        mime: "image/png",
        bytes: 3,
      },
    ]);
    expect(draftAttachmentFiles(result.current.files[0])?.original).toBe(image);
    expect(readAsDataURL).not.toHaveBeenCalled();
  });

  const ATTACHED = [
    {
      name: "kept.png",
      content: "data:image/png;base64,a2VwdA==",
      type: "image/png",
    },
  ];

  function renderWithImages(model: string, capsResolves: boolean) {
    catalogEventBus({
      "catalog.caps": {
        schema_version: 1,
        sections: { caps: capsResolves ? STUB_CAPS_RESPONSE : null },
      },
    });
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    chat.threads[chatId].thread.model = model;
    chat.threads[chatId].attached_images = [...ATTACHED];
    const store = setUpStore({
      chat,
      // dev:true is required for host:"web" to have a usable engine endpoint;
      // without it the caps query is skipped entirely and never resolves.
      config: { host: "web", themeProps: {}, lspPort: 8001, dev: true },
    });
    store.dispatch(setBackendStatus({ status: "online" }));
    stores.push(store);
    const wrapper = ({ children }: React.PropsWithChildren) => (
      <Provider store={store}>
        <ChatThreadProvider chatId={chatId}>{children}</ChatThreadProvider>
      </Provider>
    );
    renderHook(() => useAttachedImages(), { wrapper });
    act(() => {
      store.dispatch(startEventBus());
    });
    return { store, chatId };
  }

  it("keeps attached images while caps are still loading (audit N-40)", async () => {
    const { store, chatId } = renderWithImages("openai/gpt-4o", false);
    await waitFor(() => {
      expect(
        Object.values(store.getState().eventBus.byKey).some(
          (projection) => projection?.frame?.topic === "catalog.caps",
        ),
      ).toBe(true);
    });

    // Give the reset effect a chance to (incorrectly) fire.
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(store.getState().chat.threads[chatId]?.attached_images).toEqual(
      ATTACHED,
    );
  });

  it("clears attached images once resolved caps mark the model non-multimodal", async () => {
    const { store, chatId } = renderWithImages("test", true);

    await waitFor(() => {
      expect(store.getState().chat.threads[chatId]?.attached_images).toEqual(
        [],
      );
    });
  });
});
