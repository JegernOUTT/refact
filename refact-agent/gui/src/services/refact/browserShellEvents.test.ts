import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  BROWSER_SHELL_EVENTS,
  parseShellEnvelope,
  subscribeBrowserShellEvents,
  type BrowserShellEventsHandlers,
  type BrowserShellResume,
  type ShellChannelClosed,
  type ShellChannelOpen,
  type ShellEnvelope,
  type ShellEvent,
  type ShellTabState,
} from "./browserShellEvents";

const encoder = new TextEncoder();

type Call = {
  url: string;
  body: unknown;
  headers: Headers;
  signal: AbortSignal;
  at: number;
  respond: (response: Response) => void;
};

const calls: Call[] = [];

function tab(tabId: string): ShellTabState {
  return {
    tab_id: tabId,
    url: `https://example.test/${tabId}`,
    title: `Page ${tabId}`,
    favicon_rev: 3,
    loading: true,
    progress: 0.25,
    can_go_back: true,
    can_go_forward: false,
    security: {
      level: "warning",
      cert_checks: "ignored",
      mixed_content: false,
      source: "response",
    },
    crashed: false,
    opener_tab_id: null,
    initiator: "agent",
    owner: { name: "Docs", opened_by_chat: "chat-1", last_chat: null },
    agent_access: "shared",
    zoom: 1.25,
    agent: {
      chat_id: "chat-1",
      root_chat_id: null,
      batch_id: "batch-1",
      since_ms: 1_700_000_000_000,
      step: { index: 1, action: "click", summary: "Submit" },
    },
    dialog: null,
    chooser: null,
    auth: null,
  };
}

function envelope(seq: number, event: ShellEvent, runtimeId = "runtime-a") {
  return {
    v: 1,
    runtime_id: runtimeId,
    epoch: 2,
    seq,
    ...event,
  } as ShellEnvelope;
}

const sse = (...events: ShellEnvelope[]) =>
  events
    .map((event) => `id: ${event.seq}\ndata: ${JSON.stringify(event)}\n\n`)
    .join("");

function eventStream() {
  let sink!: ReadableStreamDefaultController<Uint8Array>;
  const stream = new ReadableStream<Uint8Array>({
    start(controller) {
      sink = controller;
    },
  });
  return {
    response: new Response(stream, {
      headers: { "Content-Type": "text/event-stream; charset=utf-8" },
    }),
    write: (text: string) => sink.enqueue(encoder.encode(text)),
    send: (...events: ShellEnvelope[]) =>
      sink.enqueue(encoder.encode(sse(...events))),
    end: () => sink.close(),
  };
}

function recorder(
  resume: () => BrowserShellResume | undefined = () => undefined,
) {
  const state = {
    log: [] as string[],
    opens: [] as (boolean | undefined)[],
    batches: [] as ShellEnvelope[][],
    closed: [] as ShellChannelClosed[],
    resync: false,
  };
  const handlers: BrowserShellEventsHandlers = {
    resume,
    needsResync: () => state.resync,
    onConnecting: () => state.log.push("connecting"),
    onOpen: (detail?: ShellChannelOpen) => {
      state.log.push("open");
      state.opens.push(detail?.snapshotRequired);
    },
    onEvents: (events: ShellEnvelope[]) => state.batches.push(events),
    onClosed: (detail: ShellChannelClosed) => state.closed.push(detail),
  };
  return { state, handlers };
}

const settle = async (ms = 0) => {
  await vi.advanceTimersByTimeAsync(ms);
  await vi.advanceTimersByTimeAsync(0);
};

const config = { host: "web", lspUrl: "http://engine.test" } as const;
const stops: (() => void)[] = [];

beforeEach(() => {
  vi.useFakeTimers();
  vi.stubGlobal(
    "fetch",
    vi.fn(
      (url: string, init: RequestInit) =>
        new Promise<Response>((resolve, reject) => {
          const signal = init.signal;
          if (!(signal instanceof AbortSignal))
            throw new Error("The subscription must be abortable");
          calls.push({
            url,
            body: JSON.parse(init.body as string),
            headers: new Headers(init.headers),
            signal,
            at: Date.now(),
            respond: resolve,
          });
          signal.addEventListener(
            "abort",
            () => reject(new DOMException("aborted", "AbortError")),
            { once: true },
          );
        }),
    ),
  );
});

afterEach(() => {
  while (stops.length) stops.pop()?.();
  calls.length = 0;
  document.querySelector('meta[name="refact-gui-subscribe"]')?.remove();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

function start(
  handlers: ReturnType<typeof recorder>["handlers"],
  apiKey: string | null = "token",
  engine: Parameters<typeof subscribeBrowserShellEvents>[0] = config,
) {
  const stop = subscribeBrowserShellEvents(engine, apiKey, handlers);
  stops.push(stop);
  return stop;
}

describe("parseShellEnvelope", () => {
  const events: ShellEvent[] = [
    { type: "snapshot", tabs: [tab("t1")], downloads: [] },
    {
      type: "tab_created",
      tab: { ...tab("t2"), opener_tab_id: "t1", agent: null },
      opener_tab_id: "t1",
      disposition: "popup",
      initiator: "page",
    },
    {
      type: "tab_updated",
      tab_id: "t1",
      patch: {
        title: "New",
        progress: 1,
        agent: null,
        owner: { name: null, opened_by_chat: null, last_chat: "c" },
      },
    },
    { type: "tab_closed", tab_id: "t1", reason: "crashed" },
    {
      type: "agent_activity",
      tab_id: "t1",
      chat_id: "chat-1",
      root_chat_id: "root",
      batch_id: "batch-1",
      phase: "step",
      step: { index: 2, action: "type", summary: "Typing" },
    },
    {
      type: "agent_activity",
      tab_id: "t1",
      chat_id: "chat-1",
      root_chat_id: null,
      batch_id: "batch-1",
      phase: "end",
      ok: false,
    },
    {
      type: "dialog_opened",
      tab_id: "t1",
      dialog: {
        dialog_id: "d1",
        kind: "prompt",
        message: "Name?",
        default_prompt: "x",
        frame_origin: "https://example.test",
        during_agent: true,
        opened_ms: 10,
      },
    },
    { type: "dialog_closed", tab_id: "t1", dialog_id: "d1", by: "timeout" },
    {
      type: "file_chooser_opened",
      tab_id: "t1",
      chooser: {
        chooser_id: "c1",
        mode: "single",
        accept: [".png"],
        directory: false,
        frame_origin: "https://example.test",
        opened_ms: 11,
      },
    },
    {
      type: "file_chooser_closed",
      tab_id: "t1",
      chooser_id: "c1",
      by: "navigation",
    },
    {
      type: "auth_required",
      tab_id: "t1",
      auth: {
        auth_id: "a1",
        origin: "http://example.test",
        realm: "Staff",
        scheme: "basic",
        is_proxy: false,
        retry: true,
        insecure: true,
        opened_ms: 12,
      },
    },
    { type: "auth_resolved", tab_id: "t1", auth_id: "a1", by: "cancel" },
    {
      type: "download_updated",
      download: {
        download_id: "dl",
        tab_id: null,
        url: "https://example.test/a.zip",
        origin: "https://example.test",
        filename: "a.zip",
        mime: null,
        total_bytes: null,
        received_bytes: 5,
        state: "in_progress",
        actor: "agent",
        started_ms: 1,
        finished_ms: null,
        error: null,
        available: false,
      },
    },
    { type: "download_removed", download_id: "dl" },
    {
      type: "find_updated",
      tab_id: "t1",
      find_seq: 4,
      matches: 1001,
      active: 3,
      capped: true,
    },
    { type: "runtime_changed", new_runtime_id: null },
    { type: "resync" },
  ];

  it("accepts every contract event type unchanged", () => {
    for (const [index, event] of events.entries()) {
      const value = envelope(index, event);
      expect(parseShellEnvelope(JSON.parse(JSON.stringify(value)))).toEqual(
        value,
      );
    }
  });

  it("ignores additive fields, keeps unknown event types and allows a runtime-less snapshot", () => {
    expect(
      parseShellEnvelope({ ...envelope(1, events[3]), added: 1, patch_v2: {} }),
    ).toEqual(envelope(1, events[3]));
    expect(
      parseShellEnvelope({
        ...envelope(5, { type: "resync" }),
        type: "bookmarks_changed",
      }),
    ).toEqual({
      v: 1,
      runtime_id: "runtime-a",
      epoch: 2,
      seq: 5,
      type: "unknown",
      event_type: "bookmarks_changed",
    });
    expect(
      parseShellEnvelope({
        v: 1,
        runtime_id: null,
        epoch: 0,
        seq: 0,
        type: "snapshot",
        tabs: [],
        downloads: [],
      }),
    ).toMatchObject({ runtime_id: null, type: "snapshot" });
  });

  it("rejects envelopes that break the contract", () => {
    const snapshot = envelope(1, events[0]) as Record<string, unknown>;
    const brokenTab = { ...tab("t1"), progress: 2 };
    const missingTitle: Partial<ShellTabState> = { ...tab("t1") };
    delete missingTitle.title;
    for (const value of [
      { ...snapshot, v: 2 },
      { ...snapshot, seq: -1 },
      { ...snapshot, epoch: "2" },
      { ...snapshot, runtime_id: "" },
      { ...snapshot, tabs: [brokenTab] },
      { ...snapshot, tabs: [missingTitle] },
      { ...snapshot, downloads: undefined },
      envelope(1, { ...events[3], reason: "boom" } as unknown as ShellEvent),
      envelope(1, { type: "tab_updated", tab_id: "t1", patch: { zoom: 0 } }),
      envelope(1, {
        type: "find_updated",
        tab_id: "t1",
        find_seq: 1.5,
        matches: 0,
        active: 0,
        capped: false,
      }),
      null,
      "text",
    ])
      expect(parseShellEnvelope(value)).toBeNull();
  });
});

describe("subscribeBrowserShellEvents (standalone stream)", () => {
  it("posts the subscription with auth, batches events and resumes after the stream ends", async () => {
    const position = { runtime_id: "runtime-a", epoch: 2, seq: 3 };
    const point: { resume?: BrowserShellResume } = {};
    const { state, handlers } = recorder(() => point.resume);
    start(handlers);
    await settle();
    expect(calls).toHaveLength(1);
    expect(calls[0].url).toBe(`http://engine.test${BROWSER_SHELL_EVENTS}`);
    expect(calls[0].body).toEqual({});
    expect(calls[0].headers.get("Authorization")).toBe("Bearer token");
    expect(calls[0].headers.get("Accept")).toBe("text/event-stream");

    const stream = eventStream();
    calls[0].respond(stream.response);
    await settle();
    expect(state.log).toEqual(["connecting", "open"]);
    stream.send(
      envelope(1, { type: "snapshot", tabs: [tab("t1")], downloads: [] }),
      envelope(2, { type: "tab_updated", tab_id: "t1", patch: { title: "A" } }),
    );
    stream.write(": keepalive\n\n");
    stream.write(
      `data: ${JSON.stringify(
        envelope(3, { type: "tab_closed", tab_id: "t1", reason: "user" }),
      )}\r\n`,
    );
    stream.write("\r\n");
    await settle();
    expect(state.batches).toEqual([]);
    await settle(50);
    expect(
      state.batches.map((batch) => batch.map((event) => event.seq)),
    ).toEqual([[1, 2, 3]]);

    point.resume = position;
    stream.end();
    await settle();
    expect(state.closed).toEqual([{ error: "The browser event stream ended" }]);
    await settle(249);
    expect(calls).toHaveLength(1);
    await settle(1);
    expect(calls).toHaveLength(2);
    expect(calls[1].body).toEqual({ resume: position });
  });

  it("backs off from 250 ms to at most 5 s while connecting fails, and resets after a healthy stream", async () => {
    const { state, handlers } = recorder();
    start(handlers);
    await settle();
    const delays: number[] = [];
    for (let attempt = 0; attempt < 7; attempt += 1) {
      calls[calls.length - 1].respond(
        new Response(
          JSON.stringify({ detail: "Registry busy", code: "invalid_request" }),
          { status: 503, headers: { "Content-Type": "application/json" } },
        ),
      );
      await settle();
      const failedAt = Date.now();
      const before = calls.length;
      await settle(6000);
      expect(calls).toHaveLength(before + 1);
      delays.push(calls[calls.length - 1].at - failedAt);
    }
    expect(delays).toEqual([250, 500, 1000, 2000, 4000, 5000, 5000]);
    expect(state.closed.at(-1)).toEqual({ error: "Registry busy" });

    const stream = eventStream();
    calls[calls.length - 1].respond(stream.response);
    await settle(1000);
    stream.end();
    await settle();
    const ended = Date.now();
    await settle(6000);
    expect(calls[calls.length - 1].at - ended).toBe(250);
  });

  it("reconnects at once after a terminal event, however young the stream", async () => {
    const { state, handlers } = recorder();
    start(handlers);
    await settle();
    const stream = eventStream();
    calls[0].respond(stream.response);
    await settle();
    stream.send(envelope(0, { type: "snapshot", tabs: [], downloads: [] }));
    await settle(1000);
    stream.send(
      envelope(1, { type: "runtime_changed", new_runtime_id: "runtime-b" }),
    );
    await settle();
    expect(state.batches.at(-1)?.map((event) => event.type)).toEqual([
      "runtime_changed",
    ]);
    expect(state.closed).toEqual([{}]);
    expect(calls).toHaveLength(2);

    const quick = eventStream();
    calls[1].respond(quick.response);
    await settle();
    quick.send(envelope(1, { type: "resync" }));
    await settle();
    expect(state.closed).toEqual([{}, {}]);
    expect(calls).toHaveLength(3);

    const failed = calls[2];
    failed.respond(new Response("down", { status: 502 }));
    await settle();
    expect(calls).toHaveLength(3);
    await settle(250);
    expect(calls).toHaveLength(4);
  });

  it("does not retry a refusal that cannot succeed", async () => {
    for (const [status, code] of [
      [403, "untrusted_caller"],
      [422, "invalid_request"],
      [429, "too_many_subscribers"],
    ] as const) {
      const { state, handlers } = recorder();
      const stop = start(handlers);
      await settle();
      const call = calls[calls.length - 1];
      call.respond(
        new Response(JSON.stringify({ detail: `refused ${status}`, code }), {
          status,
          headers: { "Content-Type": "application/json" },
        }),
      );
      await settle(10_000);
      expect(calls[calls.length - 1]).toBe(call);
      expect(state.closed).toEqual([
        { error: `refused ${status}`, permanent: true },
      ]);
      stop();
    }
  });

  it("tells whether the opened request still owes a snapshot", async () => {
    const point: { resume?: BrowserShellResume } = {};
    const { state, handlers } = recorder(() => point.resume);
    start(handlers);
    await settle();
    const first = eventStream();
    calls[0].respond(first.response);
    await settle();
    point.resume = { runtime_id: "runtime-a", epoch: 2, seq: 4 };
    first.end();
    await settle(250);
    expect(calls[1].body).toEqual({ resume: point.resume });
    const second = eventStream();
    calls[1].respond(second.response);
    await settle();
    point.resume = undefined;
    second.send(envelope(5, { type: "resync" }));
    await settle();
    expect(calls[2].body).toEqual({});
    calls[2].respond(eventStream().response);
    await settle();
    expect(state.opens).toEqual([true, false, true]);
  });

  it("reconnects when 30 s pass without a byte, while keep-alive comments hold the stream open", async () => {
    const { state, handlers } = recorder();
    start(handlers);
    await settle();
    const stream = eventStream();
    calls[0].respond(stream.response);
    await settle(25_000);
    stream.write(": keepalive\n\n");
    await settle(29_000);
    expect(calls).toHaveLength(1);
    expect(state.closed).toEqual([]);
    await settle(1000);
    expect(calls[0].signal.aborted).toBe(true);
    expect(state.closed).toEqual([
      { error: "The browser event stream timed out" },
    ]);
    await settle(250);
    expect(calls).toHaveLength(2);
  });

  it("restarts without a resume point when the applied batch needs a resync", async () => {
    const { state, handlers } = recorder(() =>
      state.resync ? undefined : { runtime_id: "runtime-a", epoch: 2, seq: 1 },
    );
    handlers.onEvents = (events) => {
      state.batches.push(events);
      if (events.some((event) => event.seq === 5)) state.resync = true;
    };
    start(handlers);
    await settle();
    expect(calls[0].body).toEqual({
      resume: { runtime_id: "runtime-a", epoch: 2, seq: 1 },
    });
    const stream = eventStream();
    calls[0].respond(stream.response);
    await settle();
    stream.send(
      envelope(5, { type: "tab_closed", tab_id: "t1", reason: "user" }),
    );
    await settle(50);
    expect(calls[0].signal.aborted).toBe(true);
    expect(state.closed).toEqual([{}]);
    await settle(250);
    expect(calls).toHaveLength(2);
    expect(calls[1].body).toEqual({});
  });

  it("asks for a resync when an event is malformed", async () => {
    const { state, handlers } = recorder();
    start(handlers);
    await settle();
    const stream = eventStream();
    calls[0].respond(stream.response);
    await settle();
    stream.send(envelope(1, { type: "snapshot", tabs: [], downloads: [] }));
    stream.write(
      'data: {"v":1,"runtime_id":"runtime-a","epoch":2,"seq":2,"type":"tab_closed"}\n\n',
    );
    await settle();
    expect(state.closed).toEqual([
      { error: "A browser event is malformed", resync: true },
    ]);
    expect(
      state.batches.map((batch) => batch.map((event) => event.seq)),
    ).toEqual([[1]]);
  });

  it("refuses a response that is not an event stream", async () => {
    const { state, handlers } = recorder();
    start(handlers);
    await settle();
    calls[0].respond(
      new Response("<html>", { headers: { "Content-Type": "text/html" } }),
    );
    await settle();
    expect(state.log).toEqual(["connecting"]);
    expect(state.closed).toEqual([
      { error: "The browser event stream has an unexpected type" },
    ]);
  });

  it("stops without reporting or reconnecting", async () => {
    const { state, handlers } = recorder();
    const stop = start(handlers);
    await settle();
    const stream = eventStream();
    calls[0].respond(stream.response);
    await settle();
    stream.send(envelope(1, { type: "snapshot", tabs: [], downloads: [] }));
    await settle();
    expect(state.batches).toEqual([]);
    stop();
    expect(calls[0].signal.aborted).toBe(true);
    expect(state.batches).toHaveLength(1);
    await settle(10_000);
    expect(calls).toHaveLength(1);
    expect(state.closed).toEqual([]);
  });
});

describe("subscribeBrowserShellEvents (engine-served page)", () => {
  it("uses the standalone endpoint with the resume point even on a page that offers /v1/gui/subscribe", async () => {
    document.head.insertAdjacentHTML(
      "beforeend",
      '<meta name="refact-gui-subscribe" content="1">',
    );
    const resume: BrowserShellResume = {
      runtime_id: "runtime-a",
      epoch: 2,
      seq: 7,
    };
    const { state, handlers } = recorder(() => resume);
    start(handlers, "token", { host: "web", engineServed: true });
    await settle();
    expect(calls).toHaveLength(1);
    expect(calls[0].url).toBe(BROWSER_SHELL_EVENTS);
    expect(calls[0].body).toEqual({ resume });
    expect(calls[0].headers.get("Authorization")).toBe("Bearer token");
    const stream = eventStream();
    calls[0].respond(stream.response);
    await settle();
    stream.send(
      envelope(8, { type: "tab_closed", tab_id: "t1", reason: "user" }),
    );
    await settle(50);
    expect(state.log).toEqual(["connecting", "open"]);
    expect(state.opens).toEqual([false]);
    expect(
      state.batches.map((batch) => batch.map((event) => event.seq)),
    ).toEqual([[8]]);
    expect(calls.map((call) => call.url)).toEqual([BROWSER_SHELL_EVENTS]);
  });
});
