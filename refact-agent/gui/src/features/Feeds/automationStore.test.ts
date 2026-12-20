import { http, HttpResponse } from "msw";
import { afterEach, describe, expect, it, vi } from "vitest";
import { setUpStore, type AppStore } from "../../app/store";
import { chatSnapshot } from "../../__tests__/chatBusFixture";
import { server } from "../../utils/mockServer";
import { waitFor } from "../../utils/test-utils";
import { applyChatEvent } from "../Chat/Thread/actions";
import { setApiKey } from "../Config/configSlice";
import {
  IDLE_AUTOMATION,
  MIN_LOAD_INTERVAL_MS,
  automationState,
  dismissAutomationError,
  resetAutomationStore,
  runAutomation,
  subscribeAutomation,
} from "./automationStore";

const config = {
  host: "ide" as const,
  lspPort: 8001,
  lspUrl: "http://127.0.0.1:8001",
  themeProps: {},
  apiKey: "one",
};

const view = (enabled = false, feeds: unknown[] = []) => ({
  desktop: { enabled, available: true },
  feeds,
});

function deferred<T>() {
  let resolve: (value: T) => void = () => undefined;
  const promise = new Promise<T>((done) => (resolve = done));
  return { promise, resolve };
}

const stores: AppStore[] = [];
function makeStore() {
  const store = setUpStore({ config });
  stores.push(store);
  return store;
}

afterEach(() => {
  for (const store of stores.splice(0)) resetAutomationStore(store);
});

function countGets(respond: (index: number) => Response | Promise<Response>) {
  const gets: { auth: string | null; chat: string }[] = [];
  server.use(
    http.get("*/v1/chats/:id/automation", ({ request, params }) => {
      gets.push({
        auth: request.headers.get("Authorization"),
        chat: String(params.id),
      });
      return respond(gets.length - 1);
    }),
  );
  return gets;
}

describe("shared chat automation state", () => {
  it("loads once for every subscriber and shares a control's resulting snapshot", async () => {
    const store = makeStore();
    const gets = countGets(() => HttpResponse.json(view()));
    const bodies: unknown[] = [];
    server.use(
      http.post("*/v1/chats/:id/automation", async ({ request }) => {
        bodies.push(await request.json());
        return HttpResponse.json(view(true));
      }),
    );
    let calls = 0;
    const stopA = subscribeAutomation(store, "c1", () => calls++);
    const stopB = subscribeAutomation(store, "c1", () => calls++);
    await waitFor(() =>
      expect(automationState(store, "c1").snapshot?.desktop.enabled).toBe(
        false,
      ),
    );
    expect(gets).toEqual([{ auth: "Bearer one", chat: "c1" }]);
    await expect(runAutomation(store, "c1", "desktop_start")).resolves.toBe(
      true,
    );
    expect(bodies).toEqual([{ op: "desktop_start", args: {} }]);
    expect(automationState(store, "c1")).toMatchObject({
      snapshot: { desktop: { enabled: true } },
      busy: false,
      pendingOp: null,
      error: null,
    });
    expect(calls).toBeGreaterThan(0);
    stopA();
    stopB();
  });

  it("refetches on its own chat's feed_updated and on reconnect snapshots only", async () => {
    const store = makeStore();
    const gets = countGets(() => HttpResponse.json(view()));
    const stop = subscribeAutomation(store, "c1", () => undefined);
    await waitFor(() =>
      expect(automationState(store, "c1").snapshot).not.toBeNull(),
    );
    store.dispatch(
      applyChatEvent({ chat_id: "c2", seq: "1", type: "feed_updated", id: "" }),
    );
    store.dispatch(
      applyChatEvent({
        chat_id: "c1",
        seq: "1",
        type: "feed_updated",
        id: "f1",
      }),
    );
    await waitFor(() => expect(gets).toHaveLength(2));
    store.dispatch(applyChatEvent(chatSnapshot("c1", "0")));
    expect(automationState(store, "c1").stale).toBe(true);
    await waitFor(() => expect(gets).toHaveLength(3));
    await waitFor(() => expect(automationState(store, "c1").stale).toBe(false));
    expect(gets.every((get) => get.chat === "c1")).toBe(true);
    stop();
    store.dispatch(
      applyChatEvent({ chat_id: "c1", seq: "2", type: "feed_updated", id: "" }),
    );
    await new Promise((done) => setTimeout(done, 20));
    expect(gets).toHaveLength(3);
  });

  it("paces bursts of feed updates into one follow-up load", async () => {
    const store = makeStore();
    const first = deferred<Response>();
    const gets = countGets((index) =>
      index === 0 ? first.promise : HttpResponse.json(view()),
    );
    const stop = subscribeAutomation(store, "c1", () => undefined);
    await waitFor(() => expect(gets).toHaveLength(1));
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
    try {
      for (let seq = 1; seq <= 10; seq++)
        store.dispatch(
          applyChatEvent({
            chat_id: "c1",
            seq: String(seq),
            type: "feed_updated",
            id: "f1",
          }),
        );
      expect(gets).toHaveLength(1);
      first.resolve(HttpResponse.json(view()));
      await vi.advanceTimersByTimeAsync(MIN_LOAD_INTERVAL_MS * 2);
      expect(gets).toHaveLength(2);
      await vi.advanceTimersByTimeAsync(MIN_LOAD_INTERVAL_MS * 2);
      expect(gets).toHaveLength(2);
    } finally {
      stop();
      vi.useRealTimers();
    }
  });

  it("drops a load answered after a newer control result", async () => {
    const store = makeStore();
    const slow = deferred<Response>();
    countGets((index) =>
      index === 0 ? slow.promise : HttpResponse.json(view(true)),
    );
    server.use(
      http.post("*/v1/chats/:id/automation", () =>
        HttpResponse.json(view(true)),
      ),
    );
    const stop = subscribeAutomation(store, "c1", () => undefined);
    await runAutomation(store, "c1", "desktop_start");
    slow.resolve(HttpResponse.json(view(false)));
    await new Promise((done) => setTimeout(done, 20));
    expect(automationState(store, "c1").snapshot?.desktop.enabled).toBe(true);
    stop();
  });

  it("discards one identity's state and loads again for the next", async () => {
    const store = makeStore();
    const first = deferred<Response>();
    const gets = countGets((index) =>
      index === 0
        ? HttpResponse.json(view(false, [{ id: "private", name: "Private" }]))
        : index === 1
          ? first.promise
          : HttpResponse.json(view()),
    );
    const stop = subscribeAutomation(store, "c1", () => undefined);
    await waitFor(() =>
      expect(automationState(store, "c1").snapshot?.feeds).toHaveLength(1),
    );
    store.dispatch(
      applyChatEvent({ chat_id: "c1", seq: "1", type: "feed_updated", id: "" }),
    );
    await waitFor(() => expect(gets).toHaveLength(2));
    store.dispatch(setApiKey("two"));
    expect(automationState(store, "c1").snapshot).toBeNull();
    await waitFor(() => expect(gets).toHaveLength(3));
    first.resolve(
      HttpResponse.json(view(false, [{ id: "stale", name: "Old" }])),
    );
    await waitFor(() =>
      expect(automationState(store, "c1").snapshot?.feeds).toEqual([]),
    );
    expect(gets.map((get) => get.auth)).toEqual([
      "Bearer one",
      "Bearer one",
      "Bearer two",
    ]);
    stop();
  });

  it("keeps a refused control's reason through later loads until dismissed", async () => {
    const store = makeStore();
    const gets = countGets(() => HttpResponse.json(view()));
    server.use(
      http.post("*/v1/chats/:id/automation", () =>
        HttpResponse.json({ detail: "No active workflow" }, { status: 409 }),
      ),
    );
    const stop = subscribeAutomation(store, "c1", () => undefined);
    await waitFor(() => expect(gets).toHaveLength(1));
    await expect(
      runAutomation(store, "c1", "steer", { controls: { branch: "main" } }),
    ).resolves.toBe(false);
    await waitFor(() => expect(gets).toHaveLength(2));
    await waitFor(() =>
      expect(automationState(store, "c1").loading).toBe(false),
    );
    expect(automationState(store, "c1")).toMatchObject({
      error: "No active workflow",
      errorKind: "control",
    });
    dismissAutomationError(store, "c1");
    expect(automationState(store, "c1").error).toBeNull();
    stop();
  });

  it("reports a chat the engine refuses or does not have open as unavailable", async () => {
    const store = makeStore();
    countGets(() =>
      HttpResponse.json({ detail: "Chat is not open" }, { status: 404 }),
    );
    const stop = subscribeAutomation(store, "c1", () => undefined);
    await waitFor(() =>
      expect(automationState(store, "c1").unavailable).toBe(true),
    );
    expect(automationState(store, "c1").snapshot).toBeNull();
    stop();
  });

  it("frees a chat once its last control settles after its last viewer left", async () => {
    const store = makeStore();
    countGets(() => HttpResponse.json(view()));
    const answer = deferred<Response>();
    server.use(http.post("*/v1/chats/:id/automation", () => answer.promise));
    const stop = subscribeAutomation(store, "c1", () => undefined);
    await waitFor(() =>
      expect(automationState(store, "c1").snapshot).not.toBeNull(),
    );
    const started = runAutomation(store, "c1", "desktop_start");
    stop();
    expect(automationState(store, "c1").busy).toBe(true);
    answer.resolve(HttpResponse.json(view(true)));
    await expect(started).resolves.toBe(true);
    expect(automationState(store, "c1")).toBe(IDLE_AUTOMATION);
  });

  it("keeps a control's result for a chat no viewer has opened yet", async () => {
    const store = makeStore();
    const gets = countGets(() => HttpResponse.json(view()));
    server.use(
      http.post("*/v1/chats/:id/automation", () =>
        HttpResponse.json({ detail: "No display server" }, { status: 409 }),
      ),
    );
    // A draft's first start targets the created chat before it is shown.
    await expect(runAutomation(store, "c2", "desktop_start")).resolves.toBe(
      false,
    );
    expect(gets).toHaveLength(0);
    expect(automationState(store, "c2")).toMatchObject({
      error: "No display server",
      errorKind: "control",
      busy: false,
    });
    const stop = subscribeAutomation(store, "c2", () => undefined);
    await waitFor(() =>
      expect(automationState(store, "c2").snapshot).not.toBeNull(),
    );
    expect(automationState(store, "c2")).toMatchObject({
      error: "No display server",
      errorKind: "control",
    });
    stop();
    expect(automationState(store, "c2")).toBe(IDLE_AUTOMATION);
  });

  it("never asks the engine about a local draft", async () => {
    const store = makeStore();
    const gets = countGets(() => HttpResponse.json(view()));
    const stop = subscribeAutomation(store, "draft:1", () => undefined);
    await expect(
      runAutomation(store, "draft:1", "desktop_start"),
    ).resolves.toBe(false);
    await new Promise((done) => setTimeout(done, 20));
    expect(gets).toHaveLength(0);
    stop();
  });
});
