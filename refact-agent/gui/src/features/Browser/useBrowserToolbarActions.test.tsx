import { http, HttpResponse } from "msw";
import { act } from "react-dom/test-utils";
import { expect, it, vi } from "vitest";
import {
  browserEventBus,
  browserResourceKey,
} from "../../__fixtures__/browserEventBus";
import type { BrowserSelection } from "../../services/refact/browser";
import { server } from "../../utils/mockServer";
import {
  createDefaultChatState,
  render,
  waitFor,
} from "../../utils/test-utils";
import { applyChatEvent } from "../Chat/Thread/actions";
import {
  makeBrowserRuntime,
  openBrowserUi,
  selectBrowserRuntime,
  setBrowserRuntime,
} from "./browserSlice";
import { useBrowserToolbarActions } from "./useBrowserToolbarActions";

function Toolbar({ chatId }: { chatId: string }) {
  useBrowserToolbarActions(chatId);
  return null;
}

const picked = {
  selector: "button.save",
  innerText: "Save",
  bbox: { x: 10, y: 20, width: 80, height: 24 },
};
const selection = (
  picker: BrowserSelection["picker"],
  items: BrowserSelection["annotations"]["items"] = [],
): BrowserSelection => ({
  runtime_id: "runtime-a",
  tab_id: "tab-a",
  picker,
  annotations: { active: items.length > 0, items },
});

function draftContaining(chatId: string, text: string): unknown {
  const value: unknown = expect.stringContaining(text);
  const payload: unknown = expect.objectContaining({ chatId, value });
  return expect.objectContaining({ payload });
}

async function setup(
  initial: BrowserSelection = selection({
    active: false,
    token: 0,
    picked: null,
  }),
) {
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  const bus = browserEventBus();
  const key = browserResourceKey("browser.selection", chatId);
  bus.snapshot(key, initial);
  const view = render(<Toolbar chatId={chatId} />, {
    preloadedState: { chat },
  });
  const { store } = view;
  act(() => {
    store.dispatch(openBrowserUi({ chatId }));
    store.dispatch(
      setBrowserRuntime({ chatId, runtime: makeBrowserRuntime("runtime-a") }),
    );
  });
  bus.start(store);
  await waitFor(() => expect(bus.has(key)).toBe(true));
  const action = (name: string) =>
    act(() => {
      store.dispatch(
        applyChatEvent({
          type: "browser_toolbar_action",
          chat_id: chatId,
          seq: "1",
          action: name,
        }),
      );
    });
  return { ...view, chatId, bus, key, action };
}

it("inserts only the first inactive result for the picker command's token", async () => {
  let release: () => void = () => {
    throw new Error("picker did not start");
  };
  const started = vi.fn(async () => {
    await new Promise<void>((resolve) => {
      release = resolve;
    });
    return HttpResponse.json({
      status: "picker_active",
      token: 7,
      tab_id: "tab-a",
    });
  });
  server.use(http.post("*/v1/browser/element-pick", started));
  const draft = vi.spyOn(window, "postMessage");
  try {
    const { bus, key, action, store, chatId } = await setup();
    action("pick_element");
    await waitFor(() => expect(started).toHaveBeenCalledTimes(1));
    await act(() => {
      bus.snapshot(key, selection({ active: false, token: 6, picked }));
      bus.snapshot(key, selection({ active: true, token: 7, picked }));
      return Promise.resolve();
    });
    expect(draft).not.toHaveBeenCalled();
    expect(selectBrowserRuntime(store.getState(), chatId)?.picker_active).toBe(
      true,
    );
    bus.snapshot(key, selection({ active: false, token: 7, picked }));
    bus.snapshot(
      key,
      selection({
        active: false,
        token: 8,
        picked: { ...picked, innerText: "Ignore" },
      }),
    );
    await act(() => {
      release();
      return Promise.resolve();
    });
    await waitFor(() =>
      expect(draft).toHaveBeenCalledExactlyOnceWith(
        draftContaining(chatId, "Selector: button.save\nText: Save"),
        "*",
      ),
    );
    expect(bus.controls.some((control) => control.reset?.length)).toBe(false);
  } finally {
    draft.mockRestore();
  }
});

it("cancels a picker on unmount, even if its start command has not yet settled", async () => {
  let release: () => void = () => {
    throw new Error("picker did not start");
  };
  const start = vi.fn(async () => {
    await new Promise<void>((resolve) => {
      release = resolve;
    });
    return HttpResponse.json({
      status: "picker_active",
      token: 7,
      tab_id: "tab-a",
    });
  });
  const cancel = vi.fn(async ({ request }: { request: Request }) => {
    expect(await request.json()).toEqual({ chat_id: chatId });
    return HttpResponse.json({ status: "cancelled" });
  });
  server.use(
    http.post("*/v1/browser/element-pick", start),
    http.post("*/v1/browser/element-pick/cancel", cancel),
  );
  const { action, unmount, bus, key, chatId } = await setup();
  action("pick_element");
  await waitFor(() => expect(start).toHaveBeenCalledTimes(1));
  unmount();
  await waitFor(() => expect(bus.has(key)).toBe(false));
  expect(cancel).not.toHaveBeenCalled();
  release();
  await waitFor(() => expect(cancel).toHaveBeenCalledTimes(1));
});

it("uses projected annotations for the draft and issues only screenshot and clear commands", async () => {
  const commands: string[] = [];
  server.use(
    http.post("*/v1/browser/screenshot", () => {
      commands.push("screenshot");
      return HttpResponse.json({ mime: "image/png", data: "cG5n" });
    }),
    http.post("*/v1/browser/annotate/clear", () => {
      commands.push("clear");
      return HttpResponse.json({ status: "cleared" });
    }),
  );
  const draft = vi.spyOn(window, "postMessage");
  const traffic: string[] = [];
  const record = ({ request }: { request: Request }) => {
    traffic.push(new URL(request.url).pathname);
  };
  server.events.on("request:start", record);
  try {
    const { action, chatId, store } = await setup(
      selection({ active: false, token: 0, picked: null }, [
        { ...picked, type: "element", index: 1, caption: "Main action" },
      ]),
    );
    await waitFor(() =>
      expect(
        Object.values(store.getState().eventBus.byKey).some(
          (entry) => entry?.frame?.topic === "browser.selection",
        ),
      ).toBe(true),
    );
    action("annotate_send");
    await waitFor(() => expect(commands).toEqual(["screenshot", "clear"]));
    expect(draft).toHaveBeenCalledExactlyOnceWith(
      draftContaining(
        chatId,
        '[1] button.save "Main action" — "Save" (10,20 80×24)',
      ),
      "*",
    );
    expect(traffic).toEqual([
      "/v1/event-bus",
      "/v1/event-bus/control",
      "/v1/browser/screenshot",
      "/v1/browser/annotate/clear",
    ]);
  } finally {
    server.events.removeListener("request:start", record);
    draft.mockRestore();
  }
});
