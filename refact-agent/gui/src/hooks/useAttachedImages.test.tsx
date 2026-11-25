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
import { useAttachedImages } from "./useAttachedImages";
import { createDefaultChatState } from "../utils/test-utils";

describe("useAttachedImages", () => {
  const stores: AppStore[] = [];
  afterEach(() => {
    for (const store of stores.splice(0)) store.dispatch(stopEventBus());
  });

  it("keeps the native data URL for a large PNG without canvas re-encoding", async () => {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    chat.threads[chatId].thread.model = "openai/gpt-4o";
    const store = setUpStore({
      chat,
      config: { host: "web", themeProps: {}, lspPort: 8001 },
    });
    store.dispatch(setBackendStatus({ status: "online" }));

    const nativeDataUrl = "data:image/png;base64,bmF0aXZlLTQwMDB4MjI1MQ==";
    const readAsDataURL = vi
      .spyOn(FileReader.prototype, "readAsDataURL")
      .mockImplementation(function (this: FileReader) {
        Object.defineProperty(this, "result", {
          configurable: true,
          value: nativeDataUrl,
        });
        this.dispatchEvent(new ProgressEvent("load"));
      });
    const canvasSpy = vi.spyOn(document, "createElement");
    const wrapper = ({ children }: React.PropsWithChildren) => (
      <Provider store={store}>
        <ChatThreadProvider chatId={chatId}>{children}</ChatThreadProvider>
      </Provider>
    );
    const { result } = renderHook(() => useAttachedImages(), { wrapper });

    result.current.processEditedImages([
      new File(["native-png-bytes"], "4000x2251.png", {
        type: "image/png",
      }),
    ]);

    await waitFor(() => {
      expect(store.getState().chat.threads[chatId]?.attached_images).toEqual([
        {
          name: "4000x2251.png",
          content: nativeDataUrl,
          type: "image/png",
        },
      ]);
    });
    expect(readAsDataURL).toHaveBeenCalledOnce();
    expect(canvasSpy).not.toHaveBeenCalledWith("canvas");
  });

  it("ignores a late edited file read after endpoint changes away and back", async () => {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const store = setUpStore({
      chat,
      config: { host: "web", themeProps: {}, lspPort: 8001 },
    });
    const wrapper = ({ children }: React.PropsWithChildren) => (
      <Provider store={store}>
        <ChatThreadProvider chatId={chatId}>{children}</ChatThreadProvider>
      </Provider>
    );
    const readers: FileReader[] = [];
    vi.spyOn(FileReader.prototype, "readAsDataURL").mockImplementation(
      function (this: FileReader) {
        readers.push(this);
      },
    );
    const { result } = renderHook(() => useAttachedImages(), { wrapper });
    act(() =>
      result.current.processEditedImages([
        new File(["raw"], "late.png", { type: "image/png" }),
      ]),
    );
    act(() => {
      store.dispatch(updateConfig({ lspPort: 8002 }));
    });
    act(() => {
      store.dispatch(updateConfig({ lspPort: 8001 }));
    });
    Object.defineProperty(readers[0], "result", {
      value: "data:image/png;base64,bGF0ZQ==",
    });
    act(() => {
      readers[0].dispatchEvent(new ProgressEvent("load"));
    });
    await Promise.resolve();
    expect(store.getState().chat.threads[chatId]?.attached_images).toEqual([]);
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
