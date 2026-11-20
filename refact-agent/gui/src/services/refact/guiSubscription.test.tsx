import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { renderHook } from "@testing-library/react";
import { Provider } from "react-redux";
import { type PropsWithChildren } from "react";
import { setUpStore } from "../../app/store";
import {
  applyChatEvent,
  createChatWithId,
} from "../../features/Chat/Thread/actions";
import { useAppsStream } from "../../features/Apps/useAppsStream";
import { createChatEventMultiplexer } from "./chatSubscription";
import { type GuiSource, subscribeGuiSlot } from "./guiSubscription";

function requireValue<T>(value: T | undefined | null): T {
  if (value == null) throw new Error("Missing fixture value");
  return value;
}

type Slot = GuiSource & { generation: number; slot: number };
const config = { host: "web", engineServed: true } as const;
const stops: (() => void)[] = [];
const calls: {
  slots: Slot[];
  sink: ReadableStreamDefaultController<Uint8Array>;
  signal: AbortSignal;
  headers: Headers;
}[] = [];
function frame(slot: Slot, kind: number, payload: Uint8Array | number) {
  const bytes =
    typeof payload === "number"
      ? Uint8Array.of(payload >> 8, payload & 255)
      : payload;
  const value = new Uint8Array(10 + bytes.length);
  value.set([slot.slot, kind]);
  const view = new DataView(value.buffer);
  view.setUint32(2, slot.generation);
  view.setUint32(6, bytes.length);
  value.set(bytes, 10);
  return value;
}
function slotReader(source: GuiSource, token: string | null = null) {
  const state: {
    reader?: ReadableStreamDefaultReader<Uint8Array>;
    error?: unknown;
  } = {};
  stops.push(
    subscribeGuiSlot(token, source, (read) => {
      const abort = new AbortController();
      void read(abort.signal).then(
        (response) => {
          state.reader = requireValue(response.body).getReader();
        },
        (error: unknown) => {
          state.error = error;
        },
      );
      return () => abort.abort();
    }),
  );
  return state;
}
beforeEach(() => {
  vi.useFakeTimers();
  document.head.insertAdjacentHTML(
    "beforeend",
    '<meta name="refact-gui-subscribe" content="1">',
  );
  vi.stubGlobal(
    "fetch",
    vi.fn((_url: string, init: RequestInit) => {
      const { slots } = JSON.parse(init.body as string) as { slots: Slot[] };
      const stream = new ReadableStream<Uint8Array>({
        start(sink) {
          calls.push({
            slots,
            sink,
            signal: requireValue(init.signal),
            headers: new Headers(init.headers),
          });
          init.signal?.addEventListener("abort", () => sink.close(), {
            once: true,
          });
        },
      });
      return Promise.resolve(
        new Response(stream, {
          headers: { "Content-Type": "application/octet-stream" },
        }),
      );
    }),
  );
});
afterEach(() => {
  while (stops.length) stops.pop()?.();
  calls.length = 0;
  document.querySelector('meta[name="refact-gui-subscribe"]')?.remove();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

it("does not route an unauthorized slot into another caller or share a bearer request", async () => {
  const a = slotReader({ source: "sidebar" }, "a");
  const b = slotReader({ source: "sidebar" }, "b");
  await vi.advanceTimersByTimeAsync(0);
  expect(calls.map((c) => c.headers.get("Authorization"))).toEqual([
    "Bearer a",
    "Bearer b",
  ]);
  calls[0].sink.enqueue(frame(calls[0].slots[0], 2, 403));
  const second = calls[1];
  for (const byte of frame(second.slots[0], 0, 200))
    second.sink.enqueue(Uint8Array.of(byte));
  second.sink.enqueue(frame(second.slots[0], 1, Uint8Array.of(99)));
  await vi.advanceTimersByTimeAsync(0);
  expect(a.error).toMatchObject({ status: 403 });
  expect(a.reader).toBeUndefined();
  expect((await requireValue(b.reader).read()).value).toEqual(
    Uint8Array.of(99),
  );
});

it("limits lagging consumers and discards cancelled slot bytes without ending a sibling", async () => {
  const slow = slotReader({ source: "apps" });
  const cancelled = slotReader({ source: "apps" });
  const healthy = slotReader({ source: "sidebar" });
  await vi.advanceTimersByTimeAsync(0);
  const { slots, sink } = calls[0];
  for (const slot of slots) sink.enqueue(frame(slot, 0, 200));
  await vi.advanceTimersByTimeAsync(0);
  await requireValue(cancelled.reader).cancel();
  sink.enqueue(frame(slots[1], 1, Uint8Array.of(1)));
  for (let i = 0; i < 33; i++)
    sink.enqueue(frame(slots[0], 1, new Uint8Array(65536)));
  sink.enqueue(frame(slots[2], 1, Uint8Array.of(42)));
  await vi.advanceTimersByTimeAsync(0);
  await expect(requireValue(slow.reader).read()).rejects.toThrow(
    "backlog exceeded",
  );
  expect((await requireValue(healthy.reader).read()).value).toEqual(
    Uint8Array.of(42),
  );
  expect(calls).toHaveLength(1);
});

it("rejects an extra app before replacing the full healthy request", async () => {
  slotReader({ source: "sidebar" });
  slotReader({ source: "chats", chat_ids: ["c"] });
  for (let i = 0; i < 62; i++) slotReader({ source: "apps", chat_id: `c${i}` });
  await vi.advanceTimersByTimeAsync(0);
  const extra = slotReader({ source: "apps", chat_id: "extra" });
  await vi.advanceTimersByTimeAsync(0);
  expect(calls).toHaveLength(1);
  expect(calls[0].slots).toHaveLength(64);
  expect(calls[0].signal.aborted).toBe(false);
  expect(extra.error).toMatchObject({ status: 400 });
});

it("replaces the live chat watch set and removes its slot on clean EOF", async () => {
  const events = {
    onEvent: vi.fn(),
    onError: vi.fn(),
    onDisconnected: vi.fn(),
  };
  slotReader({ source: "sidebar" });
  const mux = createChatEventMultiplexer(config);
  const a = mux.subscribe("a", events);
  stops.push(a);
  await vi.advanceTimersByTimeAsync(2);
  const check = (ids: string[]) => {
    const last = requireValue(calls.at(-1));
    const slot = last.slots.find((s) => s.source === "chats");
    expect(slot).toMatchObject({ chat_ids: ids });
    last.sink.enqueue(frame(requireValue(slot), 0, 200));
    return requireValue(slot);
  };
  check(["a"]);
  const b = mux.subscribe("b", { ...events });
  stops.push(b);
  await vi.advanceTimersByTimeAsync(90);
  check(["a", "b"]);
  b();
  await vi.advanceTimersByTimeAsync(90);
  const slot = check(["a"]);
  requireValue(calls.at(-1)).sink.enqueue(frame(slot, 2, 0));
  await vi.advanceTimersByTimeAsync(1);
  expect(events.onError).not.toHaveBeenCalled();
  expect(events.onDisconnected).toHaveBeenCalledOnce();
  expect(requireValue(calls.at(-1)).slots.map((s) => s.source)).toEqual([
    "sidebar",
  ]);
});

it("waits on a cold Apps host without restarting a slow chat; retries once on real host readiness", async () => {
  slotReader({ source: "chats", chat_ids: ["slow"] });
  const store = setUpStore({
    config: { ...config, lspPort: 8001, themeProps: {} },
  });
  store.dispatch(createChatWithId({ id: "cold-host" }));
  const hook = renderHook(useAppsStream, {
    wrapper: ({ children }: PropsWithChildren) => (
      <Provider store={store}>{children}</Provider>
    ),
  });
  try {
    await vi.advanceTimersByTimeAsync(1);
    const initial = requireValue(calls.at(-1));
    const app = initial.slots.find((s) => s.source === "apps");
    expect(app).toBeDefined();
    const count = calls.length;
    initial.sink.enqueue(frame(requireValue(app), 2, 400));
    await vi.advanceTimersByTimeAsync(12_000);
    expect(calls).toHaveLength(count);
    expect(initial.signal.aborted).toBe(false);
    const id = store.getState().chat.current_thread_id;
    expect(app).toMatchObject({ chat_id: id });
    store.dispatch(
      applyChatEvent({
        type: "snapshot",
        chat_id: id,
        seq: "0",
        thread: {
          id,
          title: "Host",
          model: "",
          mode: "agent",
          tool_use: "agent",
          boost_reasoning: false,
          context_tokens_cap: null,
          include_project_info: true,
          checkpoints_enabled: true,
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
        messages: [],
        background_agents: [],
      }),
    );
    await vi.advanceTimersByTimeAsync(1);
    expect(calls).toHaveLength(count + 1);
    const restored = requireValue(calls.at(-1));
    restored.sink.enqueue(
      frame(
        requireValue(restored.slots.find((s) => s.source === "apps")),
        2,
        400,
      ),
    );
    await vi.advanceTimersByTimeAsync(12_000);
    expect(calls).toHaveLength(count + 1);
    expect(restored.signal.aborted).toBe(false);
  } finally {
    hook.unmount();
  }
});
