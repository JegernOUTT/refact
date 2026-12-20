import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import React from "react";
import { Provider } from "react-redux";
import {
  act as testingAct,
  cleanup,
  renderHook,
  waitFor,
} from "@testing-library/react";
import type { act as domAct } from "react-dom/test-utils";
import { setUpStore } from "../../app/store";
import { setEventBusAccount } from "../../services/refact/eventBus/account";
import { eventBusSlice } from "../../services/refact/eventBus/store";
import {
  CollaborationRequestError,
  IDLE_POLL_MS,
  INBOX_POLL_MS,
  READ_TIMEOUT_MS,
  invalidateCollaboration,
  invalidateInbox,
  parseSnapshot,
  postCollaborationCommand,
  useCollaboration,
  useCollaborationInbox,
  useInboxMarkRead,
} from "./client";
import type { InboxItem, Snapshot } from "./types";

const act = testingAct as typeof domAct;

type Deferred = {
  resolve: (response: Response) => void;
  promise: Promise<Response>;
};

function deferred(): Deferred {
  let resolve: (response: Response) => void = () => undefined;
  const promise = new Promise<Response>((done) => {
    resolve = done;
  });
  return { resolve, promise };
}

function snapshot(
  chatId: string,
  revision: number,
  me = "alice",
  extra: Partial<Snapshot> = {},
): Snapshot {
  return {
    chat_id: chatId,
    revision,
    me: { id: me, name: me, kind: "user" },
    members: [],
    agents: [],
    threads: [],
    reactions: [],
    decisions: [],
    questions: [],
    assignments: [],
    presence: [],
    runs: [],
    ...extra,
  };
}

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

type Call = {
  url: string;
  method: string;
  body?: Record<string, unknown>;
  signal?: AbortSignal;
};

function installFetch() {
  const calls: Call[] = [];
  const queue: Deferred[] = [];
  const fetchMock = vi.fn((input: RequestInfo | URL, init?: RequestInit) => {
    const call: Call = {
      url: String(input),
      method: init?.method ?? "GET",
      body:
        typeof init?.body === "string"
          ? (JSON.parse(init.body) as Record<string, unknown>)
          : undefined,
      signal: init?.signal ?? undefined,
    };
    calls.push(call);
    const next = deferred();
    queue.push(next);
    const signal = init?.signal;
    if (signal)
      signal.addEventListener("abort", () => next.resolve(Response.error()));
    return next.promise.then((response) => {
      if (signal?.aborted)
        throw new DOMException("The operation was aborted.", "AbortError");
      return response;
    });
  });
  vi.stubGlobal("fetch", fetchMock);
  return { calls, queue };
}

function wrapperFor(store: ReturnType<typeof setUpStore>) {
  return function Wrapper({ children }: { children: React.ReactNode }) {
    return <Provider store={store}>{children}</Provider>;
  };
}

describe("collaboration client transport", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("rejects a snapshot for another chat and fills omitted lists", () => {
    expect(() => parseSnapshot(snapshot("other", 1), "chat-1")).toThrow(
      /does not match/,
    );
    const parsed = parseSnapshot(
      {
        chat_id: "chat-1",
        revision: 3,
        me: { id: "a", name: "A", kind: "user" },
      },
      "chat-1",
    );
    expect(parsed.threads).toEqual([]);
    expect(parsed.runs).toEqual([]);
    expect(parsed.revision).toBe(3);
  });

  it("keeps a handoff's typed destination across a snapshot reload", () => {
    const raw = snapshot("chat-1", 4);
    const anchor = {
      kind: "code",
      resource: "eval.py",
      revision: "r1",
      selection: "lines=3",
    };
    raw.assignments.push({
      id: "a1",
      message_id: "m1",
      anchor,
      kind: "handoff",
      body: "Verify this line",
      author: raw.me,
      assignee: { id: "b", name: "B", kind: "agent" },
      status: "pending",
      created_at_ms: 1,
    });
    expect(parseSnapshot(raw, "chat-1").assignments[0].anchor).toEqual(anchor);
  });

  it("posts flat commands with a fresh request id and surfaces {error}", async () => {
    const { calls, queue } = installFetch();
    const connection = { config: { host: "web" as const, dev: true } };
    const first = postCollaborationCommand(connection, "chat-1", {
      type: "reply",
      message_id: "m1",
      body: "hi",
    });
    await waitFor(() => expect(calls).toHaveLength(1));
    expect(calls[0].url).toBe("/v1/chats/chat-1/collaboration");
    expect(calls[0].method).toBe("POST");
    expect(calls[0].body).toMatchObject({
      type: "reply",
      message_id: "m1",
      body: "hi",
    });
    expect(calls[0].body?.request_id).toMatch(/^[0-9a-f-]{36}$/);
    queue[0].resolve(json(snapshot("chat-1", 2)));
    await expect(first).resolves.toMatchObject({ revision: 2 });

    const second = postCollaborationCommand(connection, "chat-1", {
      type: "reply",
      message_id: "m1",
      body: "again",
    });
    await waitFor(() => expect(calls).toHaveLength(2));
    expect(calls[1].body?.request_id).not.toBe(calls[0].body?.request_id);
    queue[1].resolve(
      json({ error: "Message m1 has a discussion thread" }, 409),
    );
    const failure = await second.catch((error: unknown) => error);
    expect(failure).toBeInstanceOf(CollaborationRequestError);
    expect((failure as CollaborationRequestError).status).toBe(409);
    expect((failure as Error).message).toContain("discussion thread");
  });
});

describe("useCollaboration", () => {
  let store: ReturnType<typeof setUpStore>;
  beforeEach(() => {
    setEventBusAccount(null);
    store = setUpStore({
      config: { ...setUpStore().getState().config, host: "web", dev: true },
    });
  });
  afterEach(() => {
    cleanup();
    setEventBusAccount(null);
    vi.unstubAllGlobals();
  });

  it("applies fresh revisions and drops older out-of-order answers", async () => {
    const { calls, queue } = installFetch();
    const { result } = renderHook(() => useCollaboration("chat-1"), {
      wrapper: wrapperFor(store),
    });
    await waitFor(() => expect(calls).toHaveLength(1));
    act(() => queue[0].resolve(json(snapshot("chat-1", 5))));
    await waitFor(() => expect(result.current.snapshot?.revision).toBe(5));

    let sent: Promise<void> | undefined;
    act(() => {
      sent = result.current.send({ type: "seen", thread_id: "t1" });
    });
    await waitFor(() => expect(calls).toHaveLength(2));
    // A slow response carrying an older revision must not roll state back.
    act(() => queue[1].resolve(json(snapshot("chat-1", 4))));
    await sent;
    expect(result.current.snapshot?.revision).toBe(5);
  });

  it("fences a late command answer after access is revoked", async () => {
    const { calls, queue } = installFetch();
    const { result } = renderHook(() => useCollaboration("chat-1"), {
      wrapper: wrapperFor(store),
    });
    await waitFor(() => expect(calls).toHaveLength(1));
    act(() => queue[0].resolve(json(snapshot("chat-1", 1))));
    await waitFor(() => expect(result.current.snapshot).toBeDefined());

    let sent: Promise<void> | undefined;
    act(() => {
      sent = result.current.send({
        type: "reply",
        message_id: "m1",
        body: "in flight",
      });
    });
    await waitFor(() => expect(calls).toHaveLength(2));
    act(() => result.current.refresh());
    await waitFor(() => expect(calls).toHaveLength(3));
    act(() => queue[2].resolve(json({ error: "forbidden" }, 403)));
    await waitFor(() => expect(result.current.revoked).toBe(true));
    expect(result.current.snapshot).toBeUndefined();

    // The command issued before the denial succeeds late: it must not
    // rehydrate what the account lost.
    act(() => queue[1].resolve(json(snapshot("chat-1", 2))));
    await sent;
    expect(result.current.snapshot).toBeUndefined();
    expect(result.current.revoked).toBe(true);
  });

  it("drops the previous account's snapshot and late answers on switch", async () => {
    setEventBusAccount({ id: "alice", role: "user" });
    const { calls, queue } = installFetch();
    const { result } = renderHook(() => useCollaboration("chat-1"), {
      wrapper: wrapperFor(store),
    });
    await waitFor(() => expect(calls).toHaveLength(1));
    act(() => queue[0].resolve(json(snapshot("chat-1", 1, "alice"))));
    await waitFor(() => expect(result.current.snapshot?.me.id).toBe("alice"));

    act(() => result.current.refresh());
    await waitFor(() => expect(calls).toHaveLength(2));
    act(() => setEventBusAccount({ id: "bob", role: "user" }));
    expect(result.current.snapshot).toBeUndefined();
    await waitFor(() => expect(calls).toHaveLength(3));

    // Alice's refresh answers after the switch; only Bob's own fetch counts.
    act(() => queue[1].resolve(json(snapshot("chat-1", 9, "alice"))));
    await Promise.resolve();
    expect(result.current.snapshot).toBeUndefined();
    act(() => queue[2].resolve(json(snapshot("chat-1", 3, "bob"))));
    await waitFor(() => expect(result.current.snapshot?.me.id).toBe("bob"));
  });

  it("refuses a stale send after the chat changed and hides data when disabled", async () => {
    const { calls, queue } = installFetch();
    const { result, rerender } = renderHook(
      ({ chatId, enabled }: { chatId: string; enabled: boolean }) =>
        useCollaboration(chatId, { enabled }),
      {
        wrapper: wrapperFor(store),
        initialProps: { chatId: "chat-1", enabled: true },
      },
    );
    await waitFor(() => expect(calls).toHaveLength(1));
    act(() => queue[0].resolve(json(snapshot("chat-1", 1))));
    await waitFor(() => expect(result.current.snapshot).toBeDefined());
    const staleSend = result.current.send;

    rerender({ chatId: "chat-2", enabled: true });
    expect(result.current.snapshot).toBeUndefined();
    await waitFor(() => expect(calls).toHaveLength(2));
    expect(calls[1].url).toContain("/chats/chat-2/");
    await expect(
      staleSend({ type: "reply", message_id: "m1", body: "x" }),
    ).rejects.toThrow(/no longer open/);
    expect(calls.filter((call) => call.method === "POST")).toHaveLength(0);

    act(() => queue[1].resolve(json(snapshot("chat-2", 1))));
    await waitFor(() =>
      expect(result.current.snapshot?.chat_id).toBe("chat-2"),
    );
    rerender({ chatId: "chat-2", enabled: false });
    expect(result.current.snapshot).toBeUndefined();
    expect(result.current.loading).toBe(false);
  });
});

describe("collaboration reads slower than their poll", () => {
  let store: ReturnType<typeof setUpStore>;
  beforeEach(() => {
    setEventBusAccount(null);
    store = setUpStore({
      config: { ...setUpStore().getState().config, host: "web", dev: true },
    });
    vi.useFakeTimers({
      toFake: [
        "setTimeout",
        "clearTimeout",
        "setInterval",
        "clearInterval",
        "Date",
      ],
    });
  });
  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    setEventBusAccount(null);
    vi.unstubAllGlobals();
  });

  /** Move the fake clock and let every answer it unblocks reach React. */
  async function advance(ms: number) {
    await act(async () => {
      await vi.advanceTimersByTimeAsync(ms);
    });
  }

  function inboxItem(id: string): InboxItem {
    return {
      id,
      chat_id: "chat-1",
      message_id: "m1",
      kind: "mention",
      title: id,
      created_at_ms: 1,
      read: false,
      thread_id: null,
    };
  }

  /** Hide the document so no poll runs; returns the restore. */
  function hideDocument() {
    Object.defineProperty(document, "visibilityState", {
      configurable: true,
      get: () => "hidden",
    });
    return () => {
      Reflect.deleteProperty(document, "visibilityState");
    };
  }

  it("lets a snapshot read outlast poll ticks instead of restarting it", async () => {
    const { calls, queue } = installFetch();
    const { result } = renderHook(() => useCollaboration("chat-1"), {
      wrapper: wrapperFor(store),
    });
    expect(calls).toHaveLength(1);
    // Three idle polls fall due while the first read is still computing.
    await advance(3 * IDLE_POLL_MS);
    expect(calls).toHaveLength(1);
    expect(calls[0].signal?.aborted).toBe(false);
    expect(result.current.loading).toBe(true);

    queue[0].resolve(json(snapshot("chat-1", 1)));
    await advance(0);
    expect(result.current.loading).toBe(false);
    expect(result.current.snapshot?.revision).toBe(1);
    // Skipped polls owe nothing; polling resumes once nothing is in flight.
    expect(calls).toHaveLength(1);
    await advance(IDLE_POLL_MS);
    expect(calls).toHaveLength(2);
  });

  it("owes one follow-up to refreshes made during a slow snapshot read", async () => {
    const { calls, queue } = installFetch();
    const { result } = renderHook(() => useCollaboration("chat-1"), {
      wrapper: wrapperFor(store),
    });
    // Another chat's invalidation owes this one nothing.
    act(() => invalidateCollaboration("chat-2"));
    queue[0].resolve(json(snapshot("chat-1", 1)));
    await advance(0);
    expect(result.current.snapshot?.revision).toBe(1);
    expect(calls).toHaveLength(1);

    act(() => result.current.refresh());
    expect(calls).toHaveLength(2);
    act(() => {
      invalidateCollaboration("chat-1");
      invalidateCollaboration(null);
      result.current.refresh();
    });
    expect(calls).toHaveLength(2);
    expect(calls[1].signal?.aborted).toBe(false);
    queue[1].resolve(json(snapshot("chat-1", 2)));
    await advance(0);
    expect(result.current.snapshot?.revision).toBe(2);
    // The read may predate those changes: one follow-up serves them all.
    expect(calls).toHaveLength(3);
    queue[2].resolve(json(snapshot("chat-1", 3)));
    await advance(0);
    expect(result.current.snapshot?.revision).toBe(3);
    expect(calls).toHaveLength(3);
  });

  it("keeps a write's answer over a slow read that predates it", async () => {
    const { calls, queue } = installFetch();
    const { result } = renderHook(() => useCollaboration("chat-1"), {
      wrapper: wrapperFor(store),
    });
    let sent: Promise<void> | undefined;
    act(() => {
      sent = result.current.send({
        type: "reply",
        message_id: "m1",
        body: "x",
      });
    });
    expect(calls).toHaveLength(2);
    queue[1].resolve(json(snapshot("chat-1", 2)));
    await advance(0);
    await sent;
    expect(result.current.snapshot?.revision).toBe(2);
    // The write's invalidation waits for the slow read instead of restarting it.
    act(() => invalidateCollaboration("chat-1"));
    expect(calls).toHaveLength(2);

    queue[0].resolve(json(snapshot("chat-1", 1)));
    await advance(0);
    expect(result.current.snapshot?.revision).toBe(2);
    expect(calls).toHaveLength(3);
    const bob = { id: "bob", name: "bob", kind: "user" as const };
    queue[2].resolve(
      json(
        snapshot("chat-1", 2, "alice", {
          presence: [{ actor: bob, message_id: null, typing: false, at_ms: 1 }],
        }),
      ),
    );
    await advance(0);
    expect(result.current.snapshot?.presence.map((p) => p.actor.id)).toEqual([
      "bob",
    ]);
  });

  it("ends a hung snapshot read in a retryable timeout error", async () => {
    const { calls, queue } = installFetch();
    const { result } = renderHook(() => useCollaboration("chat-1"), {
      wrapper: wrapperFor(store),
    });
    await advance(READ_TIMEOUT_MS - 1);
    expect(result.current.loading).toBe(true);
    expect(result.current.error).toBeUndefined();
    expect(calls).toHaveLength(1);

    await advance(1);
    expect(result.current.loading).toBe(false);
    expect(result.current.error).toMatch(/collaboration timed out after 60 s/);
    expect(result.current.revoked).toBe(false);
    expect(calls[0].signal?.aborted).toBe(true);

    // Retrying starts one fresh read, which clears the error.
    act(() => result.current.refresh());
    expect(calls).toHaveLength(2);
    queue[1].resolve(json(snapshot("chat-1", 1)));
    await advance(0);
    expect(result.current.error).toBeUndefined();
    expect(result.current.snapshot?.revision).toBe(1);
  });

  it("owes no follow-up once a slow read reports lost access", async () => {
    const { calls, queue } = installFetch();
    const { result } = renderHook(() => useCollaboration("chat-1"), {
      wrapper: wrapperFor(store),
    });
    act(() => result.current.refresh());
    queue[0].resolve(json({ error: "forbidden" }, 403));
    await advance(0);
    expect(result.current.revoked).toBe(true);
    expect(calls).toHaveLength(1);
    // Polling stops as well; an explicit retry still asks again.
    await advance(2 * IDLE_POLL_MS);
    expect(calls).toHaveLength(1);
    act(() => result.current.refresh());
    expect(calls).toHaveLength(2);
  });

  it("restarts a slow read on reconnect or chat switch and ignores stale refreshes", async () => {
    const { calls, queue } = installFetch();
    const { result, rerender } = renderHook(
      ({ chatId }: { chatId: string }) => useCollaboration(chatId),
      { wrapper: wrapperFor(store), initialProps: { chatId: "chat-1" } },
    );
    expect(calls).toHaveLength(1);
    // A reconnect fences the read in flight, so it is replaced at once.
    act(() => {
      store.dispatch(
        eventBusSlice.actions.statusChanged({ status: "connected" }),
      );
    });
    expect(calls).toHaveLength(2);
    expect(calls[0].signal?.aborted).toBe(true);
    const staleRefresh = result.current.refresh;

    rerender({ chatId: "chat-2" });
    expect(calls).toHaveLength(3);
    expect(calls[1].signal?.aborted).toBe(true);
    expect(calls[2].url).toContain("/chats/chat-2/");
    // A refresh kept from chat-1 neither reads it nor disturbs chat-2.
    act(() => staleRefresh());
    expect(calls).toHaveLength(3);
    expect(calls[2].signal?.aborted).toBe(false);
    queue[2].resolve(json(snapshot("chat-2", 1)));
    await advance(0);
    expect(result.current.snapshot?.chat_id).toBe("chat-2");
  });

  it("lets a slow inbox read outlast poll ticks and owes it one follow-up", async () => {
    const { calls, queue } = installFetch();
    const { result } = renderHook(() => useCollaborationInbox("chat-1"), {
      wrapper: wrapperFor(store),
    });
    expect(calls).toHaveLength(1);
    expect(calls[0].url).toBe("/v1/collaboration/inbox");
    // A large project's inbox took over 24 s: two polls fall due meanwhile.
    await advance(2 * INBOX_POLL_MS);
    expect(calls).toHaveLength(1);
    expect(calls[0].signal?.aborted).toBe(false);
    expect(result.current.loading).toBe(true);
    act(() => {
      invalidateInbox();
      invalidateCollaboration(null);
      result.current.refresh();
    });
    expect(calls).toHaveLength(1);

    queue[0].resolve(json({ items: [inboxItem("i1")] }));
    await advance(0);
    expect(result.current.loading).toBe(false);
    expect(result.current.items.map((item) => item.id)).toEqual(["i1"]);
    expect(calls).toHaveLength(2);
    queue[1].resolve(json({ items: [] }));
    await advance(0);
    expect(result.current.items).toEqual([]);
    expect(calls).toHaveLength(2);
  });

  it("ends a hung inbox read in a visible error that a retry recovers", async () => {
    const restoreVisibility = hideDocument();
    try {
      const { calls, queue } = installFetch();
      const { result } = renderHook(() => useCollaborationInbox("chat-1"), {
        wrapper: wrapperFor(store),
      });
      await advance(READ_TIMEOUT_MS - 1);
      expect(result.current.loading).toBe(true);
      expect(result.current.error).toBeUndefined();

      await advance(1);
      expect(result.current.loading).toBe(false);
      expect(result.current.error).toMatch(/inbox timed out after 60 s/);
      expect(calls).toHaveLength(1);
      expect(calls[0].signal?.aborted).toBe(true);

      act(() => result.current.refresh());
      expect(calls).toHaveLength(2);
      queue[1].resolve(json({ items: [inboxItem("i1")] }));
      await advance(0);
      expect(result.current.error).toBeUndefined();
      expect(result.current.items.map((item) => item.id)).toEqual(["i1"]);
    } finally {
      restoreVisibility();
    }
  });

  it("restarts a slow inbox read for a new account or a reconnect", async () => {
    setEventBusAccount({ id: "alice", role: "user" });
    const { calls, queue } = installFetch();
    const { result } = renderHook(() => useCollaborationInbox("chat-1"), {
      wrapper: wrapperFor(store),
    });
    queue[0].resolve(json({ items: [inboxItem("a1")] }));
    await advance(0);
    expect(result.current.items.map((item) => item.id)).toEqual(["a1"]);
    act(() => result.current.refresh());
    expect(calls).toHaveLength(2);

    act(() => setEventBusAccount({ id: "bob", role: "user" }));
    expect(result.current.items).toEqual([]);
    expect(calls).toHaveLength(3);
    expect(calls[1].signal?.aborted).toBe(true);
    act(() => {
      store.dispatch(
        eventBusSlice.actions.statusChanged({ status: "connected" }),
      );
    });
    expect(calls).toHaveLength(4);
    expect(calls[2].signal?.aborted).toBe(true);
    queue[3].resolve(json({ items: [inboxItem("b1")] }));
    await advance(0);
    expect(result.current.items.map((item) => item.id)).toEqual(["b1"]);
  });

  it("aborts reads and clears their deadlines on unmount", () => {
    const { calls } = installFetch();
    const timers = vi.getTimerCount();
    const inbox = renderHook(() => useCollaborationInbox("chat-1"), {
      wrapper: wrapperFor(store),
    });
    const chat = renderHook(() => useCollaboration("chat-1"), {
      wrapper: wrapperFor(store),
    });
    expect(calls).toHaveLength(2);
    // Each hook holds a poll interval and a read deadline.
    expect(vi.getTimerCount()).toBe(timers + 4);
    inbox.unmount();
    chat.unmount();
    expect(calls.every((call) => call.signal?.aborted)).toBe(true);
    expect(vi.getTimerCount()).toBe(timers);
  });
});

describe("useInboxMarkRead", () => {
  afterEach(() => {
    cleanup();
    vi.unstubAllGlobals();
  });

  it("posts read_inbox to the item's own chat", async () => {
    const store = setUpStore({
      config: { ...setUpStore().getState().config, host: "web", dev: true },
    });
    const { calls, queue } = installFetch();
    const { result } = renderHook(() => useInboxMarkRead(), {
      wrapper: wrapperFor(store),
    });
    let done: Promise<void> | undefined;
    act(() => {
      done = result.current("chat-9", "item-1");
    });
    await waitFor(() => expect(calls).toHaveLength(1));
    expect(calls[0].url).toBe("/v1/chats/chat-9/collaboration");
    expect(calls[0].body).toMatchObject({
      type: "read_inbox",
      item_id: "item-1",
    });
    queue[0].resolve(json(snapshot("chat-9", 1)));
    await done;
  });
});
