import { afterEach, describe, expect, it, vi } from "vitest";
import engineGolden from "../../../../../engine/crates/refact-runtime-api/fixtures/event-bus-v1.json";
import golden from "./event-bus-v1.fixture.json";
import { cacheBusProjection, EventBusClient } from "./client";
import {
  encodeControl,
  HEARTBEAT_DEADLINE_MS,
  isTopic,
  MAX_RECORD_BYTES,
  parseBusFrame,
  topicKeyId,
  type BusFrame,
  type ControlRequest,
  type ProjectionFrame,
  type TopicKey,
} from "./protocol";
import {
  BusTransportError,
  fetchBusTransport,
  ideBusTransport,
  readBusSse,
  type BusTransport,
} from "./transport";

const scope = { kind: "project", project_id: "test" } as const;
const roots: TopicKey = { topic: "workspace.roots", scope };
const health: TopicKey = { topic: "worker.health", scope };
const chatThread = (chat_id: string): TopicKey => ({
  topic: "chat.thread",
  scope: { ...scope, chat_id },
});
const chatPersistence: TopicKey = {
  topic: "chat.persistence",
  scope: { ...scope, chat_id: "chat-a" },
};
const topicFrame = (
  key: TopicKey,
  type: string,
  seq: string,
  subscription_revision: number,
  payload: unknown = { value: seq },
  epoch = "a",
) =>
  parseBusFrame({
    v: 1,
    ...key,
    type,
    seq,
    subscription_revision,
    payload,
    epoch,
  });
const heartbeat = parseBusFrame({
  v: 1,
  topic: "_bus",
  type: "heartbeat",
  payload: {},
});

it("validates persistence status as live chat-scoped state", () => {
  const payload = {
    status: "failed",
    reason: "source_conflict",
    incarnation: "a",
    live_version: 4,
    saved_version: 3,
    pending_since: 100,
  };
  expect(
    topicFrame(chatPersistence, "snapshot", "1", 1, payload).payload,
  ).toEqual(payload);
  expect(() =>
    topicFrame(chatPersistence, "delta", "2", 1, {
      ...payload,
      saved_version: 5,
    }),
  ).toThrow();
  expect(() =>
    topicFrame({ ...chatPersistence, scope }, "snapshot", "1", 1, payload),
  ).toThrow();
  expect(cacheBusProjection(chatPersistence)).toBe(false);
});

const closing = parseBusFrame({
  v: 1,
  topic: "_bus",
  type: "closing",
  payload: { code: "shutdown" },
});
const chunkedRoots = () =>
  golden.records
    .filter((frame) => frame.type.startsWith("snapshot_"))
    .map((frame) =>
      parseBusFrame({ ...frame, scope, subscription_revision: 1 }),
    );

async function settle() {
  await Promise.resolve();
  await Promise.resolve();
  await Promise.resolve();
}

function captureTimeouts() {
  const fakeSetTimeout = globalThis.setTimeout;
  const timeout = vi.fn((callback: () => void, delay: number) =>
    fakeSetTimeout(callback, delay),
  );
  vi.stubGlobal("setTimeout", timeout);
  return timeout;
}

function harness() {
  let receive: (frame: BusFrame) => void = () => {
    throw new Error("No stream");
  };
  const controls: ControlRequest[] = [];
  const transport = {
    open: vi.fn<BusTransport["open"]>((_signal, onFrame) => {
      receive = onFrame;
      return new Promise<void>(() => undefined);
    }),
    control: vi.fn<BusTransport["control"]>((body) => {
      controls.push(body);
      return Promise.resolve({
        request_id: body.request_id,
        subscription_revision: body.request_id,
      });
    }),
  };
  const observer = {
    status: vi.fn(),
    hello: vi.fn(),
    frame: vi.fn<(id: string, frame: ProjectionFrame) => void>(),
    invalidate: vi.fn(),
    topicError: vi.fn(),
    refreshing: vi.fn(),
  };
  const client = new EventBusClient(transport, observer, () => 0);
  const hello = (id = "connection", instance = "worker") =>
    receive(
      parseBusFrame({
        v: 1,
        topic: "_bus",
        type: "hello",
        payload: {
          connection_id: id,
          identity: {
            kind: "worker",
            instance_id: instance,
            project_id: "test",
          },
          heartbeat_interval_ms: 15000,
          heartbeat_deadline_ms: 45000,
        },
      }),
    );
  const ack = (requestId: number, revision = requestId) =>
    receive(
      parseBusFrame({
        v: 1,
        topic: "_bus",
        type: "subscription_ack",
        payload: { request_id: requestId, subscription_revision: revision },
      }),
    );
  return {
    client,
    observer,
    transport,
    controls,
    receive: (frame: BusFrame) => receive(frame),
    hello,
    ack,
  };
}

afterEach(() => {
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

describe("event-bus wire v1", () => {
  it("matches the GUI golden corpus against the engine source", () => {
    expect(golden).toEqual(engineGolden);
  });

  it("validates every engine golden record, control and topic", () => {
    for (const { topic } of golden.topics) expect(isTopic(topic)).toBe(true);
    for (const frame of golden.records)
      expect(parseBusFrame(frame)).toEqual(frame);
    for (const control of golden.controls)
      expect(encodeControl(control as ControlRequest)).toBe(
        JSON.stringify(control),
      );
  });

  it.each([0, 12, "01", "+2", "1.0", "18446744073709551616"])(
    "rejects a noncanonical sequence: %j",
    (seq) => {
      expect(() =>
        parseBusFrame({
          v: 1,
          ...roots,
          seq,
          type: "delta",
          subscription_revision: 1,
          epoch: "e",
          payload: {},
        }),
      ).toThrow("Invalid event bus frame");
    },
  );

  it("rejects a mismatched scope, absent payload, non-safe revision and unsupported version", () => {
    const frame = {
      v: 1,
      ...roots,
      seq: "1",
      type: "delta",
      subscription_revision: 1,
      epoch: "a",
      payload: [],
    };
    expect(() =>
      parseBusFrame({ ...frame, scope: { kind: "daemon" } }),
    ).toThrow();
    expect(() =>
      parseBusFrame({ ...frame, subscription_revision: 2 ** 53 }),
    ).toThrow();
    expect(() => parseBusFrame({ ...frame, payload_missing: true })).toThrow();
    expect(() => parseBusFrame({ ...frame, v: 2 })).toThrow("Unsupported");
  });

  it("parses SSE split at every byte, including UTF-8, CRLF, comments and fields", async () => {
    const frame = topicFrame(roots, "snapshot", "0", 1, { label: "café 🐸" });
    const bytes = new TextEncoder().encode(
      "\ufeff: comment\r\nevent: message\r\ndata: " +
        JSON.stringify(frame) +
        "\r\n\r\n",
    );
    const chunks = new ReadableStream<Uint8Array>({
      start(controller) {
        for (const b of bytes) controller.enqueue(Uint8Array.of(b));
        controller.close();
      },
    });
    const receive = vi.fn();
    await readBusSse(chunks, receive);
    expect(receive).toHaveBeenCalledExactlyOnceWith(frame);
  });

  it("rejects oversized records even when multiple data lines fit independently", async () => {
    const text =
      "data: " +
      "é".repeat(MAX_RECORD_BYTES / 4) +
      "\ndata: " +
      "é".repeat(MAX_RECORD_BYTES / 4) +
      "\n\n";
    const body = new ReadableStream<Uint8Array>({
      start(sink) {
        sink.enqueue(new TextEncoder().encode(text));
        sink.close();
      },
    });
    await expect(readBusSse(body, vi.fn())).rejects.toThrow("exceeds limit");
  });

  it("authenticates both fetches without putting secrets into URL or JSON", async () => {
    const fetch = vi
      .fn<typeof globalThis.fetch>()
      .mockResolvedValueOnce(
        new Response(": ready\n\n", {
          headers: { "content-type": "text/event-stream" },
        }),
      )
      .mockResolvedValueOnce(
        Response.json({ request_id: 1, subscription_revision: 1 }),
      );
    vi.stubGlobal("fetch", fetch);
    const session = new AbortController();
    const bus = fetchBusTransport("/v1/event-bus", "secret");
    await bus.open(session.signal, vi.fn());
    await bus.control(
      { connection_id: "conn", request_id: 1, replace: [roots] },
      session.signal,
    );
    expect(
      fetch.mock.calls.map(([url, opts]) => [
        url,
        opts?.credentials,
        new Headers(opts?.headers).get("authorization"),
      ]),
    ).toEqual([
      ["/v1/event-bus", "same-origin", "Bearer secret"],
      ["/v1/event-bus/control", "same-origin", "Bearer secret"],
    ]);
    expect(fetch.mock.calls[1]?.[1]?.body).not.toContain("secret");
  });
});

describe("one bus session", () => {
  it("replaces membership without reopening; waits for stream ACK and ignores prior revisions", async () => {
    const { client, hello, ack, controls, receive, observer, transport } =
      harness();
    client.replace([roots]);
    client.start();
    hello();
    await settle();
    expect(observer.status).not.toHaveBeenCalledWith("connected");
    ack(1);
    receive(topicFrame(roots, "snapshot", "0", 1));
    client.replace([roots, health]);
    await settle();
    expect(controls).toMatchObject([
      { request_id: 1, replace: [roots] },
      {
        request_id: 2,
        replace: [roots, health],
      },
    ]);
    receive(topicFrame(roots, "delta", "1", 1));
    ack(2);
    receive(topicFrame(roots, "delta", "2", 1));
    receive(topicFrame(roots, "delta", "1", 2));
    receive(topicFrame(health, "snapshot", "0", 2));
    expect(
      observer.frame.mock.calls.map(([id, frame]) => [id, frame.seq]),
    ).toEqual([
      [topicKeyId(roots), "0"],
      [topicKeyId(roots), "1"],
      [topicKeyId(health), "0"],
    ]);
    expect(transport.open).toHaveBeenCalledTimes(1);
    client.stop();
  });

  it("does not rewind a retained cursor when replacement replays an old snapshot", async () => {
    const { client, hello, ack, receive, observer } = harness();
    client.replace([roots]);
    client.start();
    hello();
    await settle();
    ack(1);
    receive(topicFrame(roots, "snapshot", "0", 1));
    client.replace([roots, health]);
    await settle();
    receive(topicFrame(roots, "snapshot", "1", 1));
    receive(topicFrame(roots, "delta", "2", 1));
    ack(2);
    receive(topicFrame(roots, "snapshot", "1", 2));
    receive(topicFrame(roots, "delta", "2", 2));
    receive(topicFrame(roots, "delta", "3", 2));
    expect(observer.frame.mock.calls.map(([, frame]) => frame.seq)).toEqual([
      "0",
      "1",
      "2",
      "3",
    ]);
    client.stop();
  });

  it("carries a reset past a rejection for a key removed while the control was in flight", async () => {
    const { client, hello, ack, receive, controls } = harness();
    client.replace([roots]);
    client.start();
    hello();
    await settle();
    ack(1);
    receive(topicFrame(roots, "snapshot", "1", 1));
    client.reset(roots);
    client.replace([roots, health]);
    await settle();
    expect(controls[1]).toMatchObject({
      request_id: 2,
      replace: [roots, health],
    });
    expect(controls[1]?.reset).toBeUndefined();
    client.replace([roots]);
    receive(
      parseBusFrame({
        v: 1,
        topic: "_bus",
        type: "topic_error",
        payload: { ...health, code: "not_found", request_id: 2 },
      }),
    );
    await settle();
    expect(controls[2]).toEqual({
      connection_id: "connection",
      request_id: 3,
      reset: [roots],
    });
    client.stop();
  });

  it("coalesces out-of-band unload and revocation by key without another GET", async () => {
    const { client, hello, ack, receive, controls, observer, transport } =
      harness();
    const a = chatThread("a");
    const b = chatThread("b");
    client.replace([a, b]);
    client.start();
    hello();
    await settle();
    ack(1);
    receive(topicFrame(a, "snapshot", "0", 1));
    receive(topicFrame(b, "snapshot", "0", 1));
    const error = (key: TopicKey, code: string) =>
      parseBusFrame({
        v: 1,
        topic: "_bus",
        type: "topic_error",
        payload: { ...key, code },
      });
    receive(error(a, "unavailable"));
    receive(error(a, "unavailable"));
    receive(topicFrame(a, "delta", "1", 1));
    receive(topicFrame(b, "delta", "1", 1));
    await settle();
    expect(observer.topicError).toHaveBeenCalledTimes(1);
    expect(observer.frame).toHaveBeenCalledTimes(3);
    expect(controls).toHaveLength(1);
    receive(topicFrame(a, "snapshot", "0", 1, {}, "new-epoch"));
    receive(topicFrame(a, "delta", "1", 1, {}, "new-epoch"));
    receive(error(b, "revoked"));
    receive(error(b, "revoked"));
    receive(topicFrame(a, "delta", "2", 1, {}, "new-epoch"));
    receive(topicFrame(b, "delta", "2", 1));
    await settle();
    expect(observer.topicError).toHaveBeenCalledTimes(2);
    expect(observer.frame).toHaveBeenCalledTimes(6);
    expect(controls).toHaveLength(1);
    expect(transport.open).toHaveBeenCalledTimes(1);
    client.stop();
  });

  it("finishes a chat chunk across an ACK, then keeps its sibling streaming after revocation", async () => {
    const { client, hello, ack, controls, receive, observer, transport } =
      harness();
    const [a, b] = [chatThread("a"), chatThread("b")];
    const payload = { chat_id: "a", messages: [] };
    const json = JSON.stringify(payload);
    const parts = [json.slice(0, 10), json.slice(10)] as const;
    const chunk = (index: 0 | 1, revision: number) =>
      topicFrame(a, "snapshot_chunk", "3", revision, {
        index,
        data: btoa(parts[index]),
      });
    const siblingSnapshot = topicFrame(b, "snapshot", "0", 1);
    const siblingDelta = topicFrame(b, "delta", "1", 2);
    const chatSnapshot = topicFrame(a, "snapshot", "3", 2, payload);
    client.replace([a, b]);
    client.start();
    try {
      hello();
      observer.invalidate.mockClear();
      await settle();
      ack(1);
      receive(siblingSnapshot);
      receive(
        topicFrame(a, "snapshot_begin", "3", 1, {
          encoding: "base64-json",
          byte_length: json.length,
          chunk_count: 2,
        }),
      );
      receive(chunk(0, 1));
      client.replace([a, b, roots]);
      await settle();
      ack(2);
      receive(chunk(1, 2));
      expect(observer.frame).toHaveBeenCalledTimes(1);
      receive(topicFrame(a, "snapshot_end", "3", 2, { chunk_count: 2 }));
      expect(observer.frame).toHaveBeenCalledTimes(2);
      receive(
        parseBusFrame({
          v: 1,
          topic: "_bus",
          type: "topic_error",
          payload: { ...a, code: "revoked" },
        }),
      );
      expect(observer.invalidate).toHaveBeenCalledExactlyOnceWith(
        topicKeyId(a),
      );
      expect(observer.topicError).toHaveBeenCalledExactlyOnceWith(
        topicKeyId(a),
        expect.objectContaining({ code: "revoked", status: 403 }),
      );
      receive(siblingDelta);
      receive(topicFrame(a, "delta", "4", 2));
      await settle();
      expect(observer.frame.mock.calls).toEqual([
        [topicKeyId(b), siblingSnapshot],
        [topicKeyId(a), chatSnapshot],
        [topicKeyId(b), siblingDelta],
      ]);
      expect(controls).toMatchObject([
        { request_id: 1, replace: [a, b] },
        { request_id: 2, replace: [a, b, roots] },
      ]);
      expect(observer.status).toHaveBeenLastCalledWith("connected");
      expect(transport.open).toHaveBeenCalledTimes(1);
    } finally {
      client.stop();
    }
  });

  it("marks a replacement chunk cut refreshing before the new epoch is decoded", async () => {
    const { client, hello, ack, receive, observer } = harness();
    client.replace([roots]);
    client.start();
    hello();
    await settle();
    ack(1);
    receive(topicFrame(roots, "snapshot", "0", 1, {}, "old"));
    const [begin, first, second, end] = chunkedRoots();
    receive(begin);
    expect(observer.refreshing).toHaveBeenCalledExactlyOnceWith(
      topicKeyId(roots),
    );
    expect(observer.frame).toHaveBeenCalledTimes(1);
    receive(first);
    receive(second);
    receive(end);
    expect(observer.frame).toHaveBeenCalledTimes(2);
    client.stop();
  });

  it("requests a reset for just the gapped key; does not consume another key’s cursor", async () => {
    const { client, hello, ack, controls, receive, observer } = harness();
    client.replace([roots, health]);
    client.start();
    hello();
    await settle();
    ack(1);
    receive(topicFrame(roots, "snapshot", "0", 1));
    receive(topicFrame(health, "snapshot", "1", 1));
    receive(topicFrame(roots, "delta", "3", 1));
    receive(topicFrame(health, "delta", "2", 1));
    await settle();
    expect(controls[1]).toEqual({
      connection_id: "connection",
      request_id: 2,
      reset: [roots],
    });
    ack(2);
    receive(topicFrame(roots, "snapshot", "5", 2, {}, "b"));
    expect(observer.frame.mock.calls.map(([, frame]) => frame.seq)).toEqual([
      "0",
      "1",
      "2",
      "5",
    ]);
    client.stop();
  });

  it("commits chunked snapshots atomically and rejects a mismatching watermark", async () => {
    const { client, hello, ack, controls, receive, observer } = harness();
    client.replace([roots]);
    client.start();
    hello();
    await settle();
    ack(1);
    const frames = chunkedRoots();
    expect(frames).toHaveLength(4);
    for (const frame of frames.slice(0, -1)) receive(frame);
    expect(observer.frame).not.toHaveBeenCalled();
    receive(frames[3]);
    expect(observer.frame.mock.calls[0]?.[1].payload).toEqual({
      workspace_roots: [],
      project_root: null,
    });
    receive(frames[0]);
    receive(parseBusFrame({ ...frames[1], seq: "12345" }));
    await settle();
    expect(controls[1]?.reset).toEqual([roots]);
    expect(observer.frame).toHaveBeenCalledTimes(1);
    client.stop();
  });

  it("retires one Review cursor and partial snapshot without dropping a continuing sibling's frames", async () => {
    const { client, hello, ack, controls, receive, observer } = harness();
    const review: TopicKey = {
      topic: "review.status",
      scope: { ...scope, resource_id: "review-a" },
    };
    const chunked = (key: TopicKey) =>
      golden.records
        .filter(({ type }) => type.startsWith("snapshot_"))
        .map((frame) =>
          parseBusFrame({
            ...frame,
            ...key,
            seq: "2",
            subscription_revision: 1,
          }),
        );
    const reviewFrames = chunked(review);
    const siblingFrames = chunked(roots);
    client.replace([review, roots]);
    client.start();
    try {
      hello();
      await settle();
      ack(1);
      receive(topicFrame(review, "snapshot", "1", 1));
      receive(topicFrame(roots, "snapshot", "1", 1));
      receive(reviewFrames[0]);
      receive(siblingFrames[0]);
      observer.frame.mockClear();

      client.retire(topicKeyId(review));
      client.replace([review, roots]);
      await settle();
      expect(controls[1]).toEqual({
        connection_id: "connection",
        request_id: 2,
        reset: [review],
      });
      for (const frame of reviewFrames.slice(1)) receive(frame);
      for (const frame of siblingFrames.slice(1)) receive(frame);
      expect(observer.frame.mock.calls.map(([id]) => id)).toEqual([
        topicKeyId(roots),
      ]);
      ack(2);
      receive(topicFrame(review, "snapshot", "1", 2));
      expect(observer.frame.mock.calls.map(([id]) => id)).toEqual([
        topicKeyId(roots),
        topicKeyId(review),
      ]);
    } finally {
      client.stop();
    }
  });

  it("keeps a remounted Review fenced through a replacement that retains it", async () => {
    const { client, hello, ack, controls, receive, observer } = harness();
    const review: TopicKey = {
      topic: "review.status",
      scope: { ...scope, resource_id: "review-a" },
    };
    client.replace([review, roots]);
    client.start();
    try {
      hello();
      await settle();
      ack(1);
      receive(topicFrame(review, "snapshot", "1", 1));
      receive(topicFrame(roots, "snapshot", "1", 1));
      observer.frame.mockClear();

      client.retire(topicKeyId(review));
      client.replace([review, roots, health]);
      await settle();
      expect(controls[1]).toMatchObject({
        request_id: 2,
        replace: [review, roots, health],
      });
      expect(controls[1]?.reset).toBeUndefined();
      ack(2);
      receive(topicFrame(review, "snapshot", "2", 2));
      const siblingDelta = topicFrame(roots, "delta", "2", 2);
      receive(siblingDelta);
      expect(observer.frame.mock.calls).toEqual([
        [topicKeyId(roots), siblingDelta],
      ]);

      await settle();
      expect(controls[2]).toMatchObject({ request_id: 3, reset: [review] });
      ack(3);
      const freshCut = topicFrame(review, "snapshot", "1", 3);
      receive(freshCut);
      expect(observer.frame.mock.calls).toEqual([
        [topicKeyId(roots), siblingDelta],
        [topicKeyId(review), freshCut],
      ]);
    } finally {
      client.stop();
    }
  });

  it("deduplicates a Review source error only within the same mount", async () => {
    const { client, hello, ack, controls, receive, observer } = harness();
    const review: TopicKey = {
      topic: "review.deliveries",
      scope: { ...scope, resource_id: "review-a" },
    };
    const unavailable = parseBusFrame({
      v: 1,
      topic: "_bus",
      type: "topic_error",
      payload: { ...review, code: "unavailable" },
    });
    client.replace([review]);
    client.start();
    try {
      hello();
      await settle();
      ack(1);
      receive(unavailable);
      receive(unavailable);
      expect(observer.topicError).toHaveBeenCalledTimes(1);

      client.retire(topicKeyId(review));
      client.replace([review]);
      await settle();
      expect(controls[1]).toMatchObject({ request_id: 2, reset: [review] });
      ack(2);
      receive(unavailable);
      receive(unavailable);
      expect(observer.topicError).toHaveBeenCalledTimes(2);
      expect(observer.topicError).toHaveBeenLastCalledWith(
        topicKeyId(review),
        expect.objectContaining({ code: "unavailable" }),
      );
    } finally {
      client.stop();
    }
  });

  it("extends liveness on heartbeat, then reconnects once after silence with per-topic cursors", async () => {
    vi.useFakeTimers();
    const { client, hello, ack, controls, receive, transport } = harness();
    client.replace([roots]);
    client.start();
    hello();
    await settle();
    ack(1);
    receive(topicFrame(roots, "snapshot", "9007199254740995", 1));
    await vi.advanceTimersByTimeAsync(44_000);
    receive(heartbeat);
    await vi.advanceTimersByTimeAsync(44_999);
    expect(transport.open).toHaveBeenCalledTimes(1);
    expect(controls).toHaveLength(1);
    await vi.advanceTimersByTimeAsync(201);
    expect(transport.open).toHaveBeenCalledTimes(2);
    hello("replacement");
    await settle();
    expect(controls[1]).toEqual({
      connection_id: "replacement",
      request_id: 1,
      replace: [{ ...roots, cursor: { epoch: "a", seq: "9007199254740995" } }],
    });
    client.stop();
  });

  it("surfaces a terminal auth failure without falling back or retrying", async () => {
    vi.useFakeTimers();
    const h = harness();
    vi.mocked(h.transport.open).mockRejectedValue(
      new BusTransportError(401, "open"),
    );
    h.client.start();
    await settle();
    expect(h.observer.status).toHaveBeenLastCalledWith(
      "failed",
      expect.objectContaining({ status: 401, code: "unauthorized" }),
    );
    await vi.advanceTimersByTimeAsync(120_000);
    expect(h.transport.open).toHaveBeenCalledTimes(1);
  });

  it("retries a replacement rejected for one key without dropping a healthy topic", async () => {
    const { client, hello, ack, controls, receive, observer, transport } =
      harness();
    client.replace([roots]);
    client.start();
    hello();
    await settle();
    ack(1);
    client.replace([roots, health]);
    await settle();
    receive(
      parseBusFrame({
        v: 1,
        topic: "_bus",
        type: "topic_error",
        payload: { ...health, code: "unauthorized", request_id: 2 },
      }),
    );
    await settle();
    expect(controls).toHaveLength(2);
    expect(observer.topicError).toHaveBeenCalledWith(
      topicKeyId(health),
      expect.objectContaining({ code: "unauthorized" }),
    );
    expect(transport.open).toHaveBeenCalledTimes(1);
    client.stop();
  });
});

describe("event-bus regressions", () => {
  it("cancels retry on offline and reconnects immediately on online", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    const online = vi.spyOn(navigator, "onLine", "get").mockReturnValue(true);
    const { client, transport } = harness();
    transport.open.mockRejectedValueOnce(new Error("Network disconnected"));
    client.start();
    try {
      await settle();
      expect(transport.open).toHaveBeenCalledTimes(1);
      expect(vi.getTimerCount()).toBe(1);

      online.mockReturnValue(false);
      window.dispatchEvent(new Event("offline"));
      document.dispatchEvent(new Event("visibilitychange"));
      client.notifyReady();
      expect(transport.open).toHaveBeenCalledTimes(1);
      expect(vi.getTimerCount()).toBe(0);

      online.mockReturnValue(true);
      window.dispatchEvent(new Event("online"));
      expect(transport.open).toHaveBeenCalledTimes(2);
      expect(vi.getTimerCount()).toBe(1);
    } finally {
      client.stop();
      online.mockRestore();
    }
  });

  it("waits for online if started offline and does not count an offline loss as a transport failure", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    const timeout = captureTimeouts();
    const online = vi.spyOn(navigator, "onLine", "get").mockReturnValue(false);
    const { client, transport } = harness();
    let disconnect: (error: Error) => void = () => undefined;
    transport.open.mockImplementationOnce(
      () => new Promise<void>((_resolve, reject) => (disconnect = reject)),
    );
    transport.open.mockRejectedValueOnce(new Error("Connection refused"));
    client.start();
    try {
      expect(transport.open).not.toHaveBeenCalled();
      expect(vi.getTimerCount()).toBe(0);

      online.mockReturnValue(true);
      window.dispatchEvent(new Event("online"));
      expect(transport.open).toHaveBeenCalledTimes(1);
      online.mockReturnValue(false);
      window.dispatchEvent(new Event("offline"));
      disconnect(new Error("Network disconnected"));
      await settle();
      expect(vi.getTimerCount()).toBe(0);

      online.mockReturnValue(true);
      window.dispatchEvent(new Event("online"));
      expect(transport.open).toHaveBeenCalledTimes(2);
      await settle();
      expect(timeout).toHaveBeenLastCalledWith(expect.any(Function), 200);
    } finally {
      client.stop();
      online.mockRestore();
    }
  });

  it("backs off after an online failure and coalesces repeated online events even if the retry fails", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    const timeout = captureTimeouts();
    const { client, transport } = harness();
    transport.open.mockRejectedValue(new Error("Connection refused"));
    client.start();
    try {
      await settle();
      expect(transport.open).toHaveBeenCalledTimes(1);
      expect(timeout).toHaveBeenLastCalledWith(expect.any(Function), 200);

      window.dispatchEvent(new Event("online"));
      window.dispatchEvent(new Event("online"));
      expect(transport.open).toHaveBeenCalledTimes(2);
      await settle();
      expect(timeout).toHaveBeenLastCalledWith(expect.any(Function), 400);
      window.dispatchEvent(new Event("online"));
      await settle();
      expect(transport.open).toHaveBeenCalledTimes(2);
      expect(vi.getTimerCount()).toBe(1);
    } finally {
      client.stop();
    }
  });

  it("retries when the document becomes visible but not when it becomes hidden", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    const setVisibility = (value: DocumentVisibilityState) =>
      Object.defineProperty(document, "visibilityState", {
        configurable: true,
        value,
      });
    setVisibility("hidden");
    const { client, transport } = harness();
    transport.open.mockRejectedValueOnce(new Error("Connection refused"));
    client.start();
    try {
      await settle();
      document.dispatchEvent(new Event("visibilitychange"));
      expect(transport.open).toHaveBeenCalledTimes(1);
      setVisibility("visible");
      document.dispatchEvent(new Event("visibilitychange"));
      expect(transport.open).toHaveBeenCalledTimes(2);
      expect(vi.getTimerCount()).toBe(1);
    } finally {
      client.stop();
      Reflect.deleteProperty(document, "visibilityState");
    }
  });

  it("aborts a half-open stream when its heartbeat deadline fires", () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    const timeout = captureTimeouts();
    const { client, observer, transport } = harness();
    client.start();
    try {
      const signal = transport.open.mock.calls[0][0];
      const [expire, delay] = timeout.mock.calls[0];
      expect(delay).toBe(HEARTBEAT_DEADLINE_MS);
      expect(signal.aborted).toBe(false);
      expire();
      expect(signal.aborted).toBe(true);
      expect(observer.status).toHaveBeenLastCalledWith("reconnecting", {
        message: "Waiting to reconnect to event bus",
      });
      expect(timeout).toHaveBeenLastCalledWith(expect.any(Function), 200);
      expect(transport.open).toHaveBeenCalledTimes(1);
    } finally {
      client.stop();
    }
  });

  it("replays new valid chat interests when one mixed replacement key is denied", async () => {
    const { client, hello, ack, controls, receive, observer, transport } =
      harness();
    const thread = chatThread("ready");
    const skills: TopicKey = { ...thread, topic: "chat.skills" };
    const denied: TopicKey = {
      ...skills,
      scope: { ...scope, chat_id: "denied" },
    };
    client.replace([roots]);
    client.start();
    hello();
    await settle();
    ack(1);
    client.replace([roots, thread, denied, skills]);
    await settle();
    expect(controls[1]?.replace).toEqual([roots, thread, denied, skills]);
    receive(
      parseBusFrame({
        v: 1,
        topic: "_bus",
        type: "topic_error",
        payload: { ...denied, code: "unauthorized", request_id: 2 },
      }),
    );
    await settle();
    expect(controls[2]?.replace).toEqual([roots, thread, skills]);
    ack(3);
    for (const key of [thread, skills]) {
      const frame = topicFrame(key, "snapshot", "0", 3);
      receive(frame);
      expect(observer.frame).toHaveBeenCalledWith(topicKeyId(key), frame);
    }
    expect(observer.topicError).toHaveBeenCalledExactlyOnceWith(
      topicKeyId(denied),
      expect.objectContaining({ code: "unauthorized" }),
    );
    expect(transport.open).toHaveBeenCalledTimes(1);
    client.stop();
  });
  it.each(["barrier first", "opened first", "terminal"] as const)(
    "revokes renderer project authority on native reattachment (%s)",
    async (order) => {
      vi.useFakeTimers();
      const host = vi.fn<(message: Record<string, unknown>) => void>();
      let deliver: (data: unknown) => void = () => undefined;
      vi.stubGlobal("refactIntellijEventBusV1", {
        send: host,
        subscribe: (receive: typeof deliver) => {
          deliver = receive;
          return () => {
            deliver = () => undefined;
          };
        },
      });
      const nextRoots: TopicKey = {
        ...roots,
        scope: { ...scope, project_id: "second" },
      };
      let cache: unknown;
      const observed: string[] = [];
      const client = new EventBusClient(
        ideBusTransport(),
        {
          status: vi.fn(),
          hello(identity) {
            observed.push(`hello:${identity.project_id}`);
            expect(cache).toBeUndefined();
            client.replace([
              identity.project_id === "second" ? nextRoots : roots,
            ]);
          },
          invalidate() {
            cache = undefined;
            observed.push("clear");
          },
          frame(_id, frame) {
            cache = frame.payload;
          },
          topicError: vi.fn(),
        },
        () => 0,
      );
      const open = (attachmentGeneration: number, sessionId: number) => {
        const ready = host.mock.calls
          .filter(([m]) => m.type === "eventBus/ready")
          .at(-1);
        if (!ready) throw new Error("Expected a native ready message");
        const openId = ready[0].openId;
        const tuple = { openId, sessionId, attachmentGeneration };
        deliver({ type: "eventBus/opened", ...tuple });
        return tuple;
      };
      const frame = (tuple: ReturnType<typeof open>, payload: unknown) =>
        deliver({ type: "eventBus/frame", ...tuple, payload });
      const hello = (project_id: string) => ({
        v: 1,
        topic: "_bus",
        type: "hello",
        payload: {
          connection_id: project_id,
          identity: { kind: "worker", instance_id: "instance", project_id },
          heartbeat_interval_ms: 15000,
          heartbeat_deadline_ms: 45000,
        },
      });
      const ack = {
        v: 1,
        topic: "_bus",
        type: "subscription_ack",
        payload: { request_id: 1, subscription_revision: 1 },
      };
      const barrier = { type: "eventBus/attachment", attachmentGeneration: 2 };
      client.start();
      try {
        const a = open(1, 1);
        frame(a, hello("test"));
        await settle();
        frame(a, ack);
        frame(a, topicFrame(roots, "snapshot", "0", 1));
        expect(cache).toBeDefined();
        const oldPin = client.pinConnection();
        frame(
          a,
          order === "terminal"
            ? { ...closing, payload: { code: "revoked" } }
            : closing,
        );
        expect(oldPin()).toBe(false);
        if (order === "opened first") await vi.advanceTimersByTimeAsync(200);
        else {
          deliver(barrier);
          expect(cache).toBeUndefined();
        }
        const b = open(2, 2);
        expect(b.openId).not.toBe(a.openId);
        expect(cache).toBeUndefined();
        if (order === "opened first") deliver(barrier);
        frame(b, hello("second"));
        await settle();
        const controls = host.mock.calls
          .map(([m]) => m)
          .filter((m) => m.type === "eventBus/control");
        expect(controls).toHaveLength(2);
        expect(controls[1]).toEqual({
          type: "eventBus/control",
          ...b,
          connectionId: "second",
          payload: {
            request_id: 1,
            replace: [{ ...nextRoots, cursor: undefined }],
          },
        });
        frame(a, ack);
        frame(a, topicFrame(roots, "snapshot", "0", 1));
        expect(cache).toBeUndefined();
        frame(b, ack);
        frame(b, topicFrame(nextRoots, "snapshot", "0", 1, "current"));
        expect(cache).toBe("current");
        expect(observed.slice(0, -1).at(-1)).toBe("clear");
        expect(observed.at(-1)).toBe("hello:second");
      } finally {
        client.stop();
      }
    },
  );

  it("accepts VS Code host messages from the webview window or its host frame within one session", async () => {
    const hostFrame = document.createElement("iframe");
    const siblingFrame = document.createElement("iframe");
    document.body.append(hostFrame, siblingFrame);
    const parent = hostFrame.contentWindow;
    const sibling = siblingFrame.contentWindow;
    if (!parent || !sibling) throw new Error("Expected iframe content windows");
    Object.defineProperties(parent, {
      0: { value: window },
      length: { value: 1 },
      frames: { value: parent },
    });
    const host = vi.fn<(message: Record<string, unknown>) => void>();
    vi.stubGlobal("acquireVsCodeApi", () => ({ postMessage: host }));
    const session = new AbortController();
    const receive = vi.fn();
    const connected = ideBusTransport().open(session.signal, receive);
    const openId = host.mock.calls[0][0].openId;
    const tuple = { openId, sessionId: 1, attachmentGeneration: 2 };
    const opened = { type: "eventBus/opened", ...tuple };
    const frame = { type: "eventBus/frame", ...tuple, payload: heartbeat };
    const send = (
      data: unknown,
      source: MessageEventSource | null,
      origin = window.location.origin,
    ) => {
      window.dispatchEvent(
        new MessageEvent("message", { data, source, origin }),
      );
    };
    try {
      send(frame, window);
      send(opened, null);
      send(opened, sibling);
      send(opened, parent, "https://unexpected.invalid");
      send(opened, window, "https://unexpected.invalid");
      send({ ...opened, openId: 0 }, window);
      send(frame, parent);
      expect(receive).not.toHaveBeenCalled();
      send(opened, window);
      send({ ...frame, sessionId: 2 }, parent);
      send(frame, sibling);
      send(frame, parent);
      send(frame, window);
      expect(receive.mock.calls).toEqual([[heartbeat], [heartbeat]]);
    } finally {
      session.abort();
      await connected;
      hostFrame.remove();
      siblingFrame.remove();
    }
    expect(host.mock.calls).toEqual([
      [{ type: "eventBus/ready", openId }],
      [{ type: "eventBus/dispose", ...tuple }],
    ]);
  });

  it.each(["unauthorized", "revoked", "shutdown", "heartbeat"] as const)(
    "handles authentic %s before IDE hello without fabricating identity",
    async (code) => {
      vi.useFakeTimers();
      const host = vi.fn<(message: Record<string, unknown>) => void>();
      let deliver: (data: unknown) => void = () => undefined;
      vi.stubGlobal("refactIntellijEventBusV1", {
        send: host,
        subscribe: (receive: typeof deliver) => {
          deliver = receive;
          return () => undefined;
        },
      });
      const status = vi.fn();
      const hello = vi.fn();
      const client = new EventBusClient(
        ideBusTransport(),
        {
          status,
          hello,
          frame: vi.fn(),
          topicError: vi.fn(),
          invalidate: vi.fn(),
        },
        () => 0,
      );
      client.start();
      try {
        const tuple = {
          openId: host.mock.calls[0][0].openId,
          sessionId: 1,
          attachmentGeneration: 1,
        };
        deliver({ type: "eventBus/opened", ...tuple });
        deliver({
          type: "eventBus/frame",
          ...tuple,
          payload:
            code === "heartbeat"
              ? heartbeat
              : { v: 1, topic: "_bus", type: "closing", payload: { code } },
        });
        await settle();
        const terminal = code === "unauthorized" || code === "revoked";
        if (terminal) {
          expect(status).toHaveBeenLastCalledWith(
            "failed",
            expect.objectContaining({ status: 403 }),
          );
        } else {
          expect(status).toHaveBeenLastCalledWith(
            "reconnecting",
            expect.objectContaining({
              message: "Waiting to reconnect to event bus",
            }),
          );
        }
        expect(hello).not.toHaveBeenCalled();
        await vi.advanceTimersByTimeAsync(500);
        expect(
          host.mock.calls.filter(
            ([message]) => message.type === "eventBus/ready",
          ),
        ).toHaveLength(terminal ? 1 : 2);
        expect(host).not.toHaveBeenCalledWith(
          expect.objectContaining({ type: "eventBus/control" }),
        );
      } finally {
        client.stop();
      }
    },
  );

  it("handles an explicit gap even at the previous watermark", async () => {
    const { client, hello, ack, controls, receive, observer } = harness();
    client.replace([roots]);
    client.start();
    hello();
    await settle();
    ack(1);
    receive(topicFrame(roots, "snapshot", "1", 1));
    receive(topicFrame(roots, "gap", "1", 1, { reason: "source_lag" }));
    receive(topicFrame(roots, "delta", "2", 1));
    await settle();
    expect(controls[1]?.reset).toEqual([roots]);
    expect(observer.refreshing).toHaveBeenCalledExactlyOnceWith(
      topicKeyId(roots),
    );
    expect(observer.frame).toHaveBeenCalledTimes(1);
    ack(2);
    receive(topicFrame(roots, "snapshot", "1", 2));
    expect(observer.frame).toHaveBeenCalledTimes(2);
    client.stop();
  });

  it("rejects an early snapshot end with the expected watermark and count", async () => {
    const { client, hello, ack, controls, receive, observer } = harness();
    client.replace([roots]);
    client.start();
    hello();
    await settle();
    ack(1);
    const [begin, first, , end] = chunkedRoots();
    receive(begin);
    receive(first);
    receive(end);
    await settle();
    expect(controls[1]?.reset).toEqual([roots]);
    expect(observer.frame).not.toHaveBeenCalled();
    client.stop();
  });

  it.each(["replace", "reset"])(
    "keeps another key's chunk assembly across a %s acknowledgment",
    async (action) => {
      const { client, hello, ack, controls, receive, observer } = harness();
      client.replace([roots, health]);
      client.start();
      hello();
      await settle();
      ack(1);
      const [begin, first, second, end] = chunkedRoots();
      receive(begin);
      receive(first);
      if (action === "reset") client.reset(health);
      else client.replace([roots]);
      await settle();
      expect(controls[1]).toMatchObject(
        action === "reset" ? { reset: [health] } : { replace: [roots] },
      );
      ack(2);
      receive(parseBusFrame({ ...second, subscription_revision: 2 }));
      expect(observer.frame).not.toHaveBeenCalled();
      receive(parseBusFrame({ ...end, subscription_revision: 2 }));
      expect(observer.frame).toHaveBeenCalledExactlyOnceWith(
        topicKeyId(roots),
        expect.objectContaining({ type: "snapshot", subscription_revision: 2 }),
      );
      await settle();
      expect(controls).toHaveLength(2);
      client.stop();
    },
  );

  it.each(["worker", "different-worker"])(
    "does not replay a chat on reconnect and discards all worker cursors after an identity change (%s)",
    async (instance) => {
      vi.useFakeTimers();
      const { client, hello, ack, controls, receive, observer } = harness();
      const chat = chatThread("a");
      client.replace([roots, chat]);
      client.start();
      hello();
      await settle();
      ack(1);
      receive(topicFrame(roots, "snapshot", "3", 1));
      receive(topicFrame(chat, "snapshot", "8", 1));
      observer.invalidate.mockClear();
      receive(closing);
      await vi.advanceTimersByTimeAsync(200);
      hello("replacement", instance);
      await settle();
      const sameWorker = instance === "worker";
      expect(controls[1]?.replace).toEqual([
        { ...roots, cursor: sameWorker ? { epoch: "a", seq: "3" } : undefined },
        chat,
      ]);
      expect(observer.invalidate).toHaveBeenCalledTimes(sameWorker ? 0 : 1);
      ack(1);
      receive(topicFrame(chat, "snapshot", "8", 1));
      expect(observer.frame).toHaveBeenCalledTimes(3);
      client.stop();
    },
  );

  it("backs off after repeated short admissions and resets after a full healthy interval", async () => {
    vi.useFakeTimers();
    const { client, hello, ack, receive, transport } = harness();
    client.start();
    for (const [i, delay] of [200, 400, 800].entries()) {
      hello(`short-${i}`);
      await settle();
      ack(1);
      receive(closing);
      await vi.advanceTimersByTimeAsync(delay - 1);
      expect(transport.open).toHaveBeenCalledTimes(i + 1);
      await vi.advanceTimersByTimeAsync(1);
      expect(transport.open).toHaveBeenCalledTimes(i + 2);
    }
    hello("healthy");
    await settle();
    ack(1);
    await vi.advanceTimersByTimeAsync(15_000);
    receive(heartbeat);
    receive(closing);
    await vi.advanceTimersByTimeAsync(200);
    expect(transport.open).toHaveBeenCalledTimes(5);
    client.stop();
  });

  it("re-adds an opened chat after not_found with a single fresh control", async () => {
    const { client, hello, ack, controls, receive, observer, transport } =
      harness();
    const chat = chatThread("a");
    transport.control.mockImplementationOnce((request) => {
      controls.push(request);
      return Promise.reject(new BusTransportError(404, "control"));
    });
    client.replace([chat]);
    client.start();
    hello();
    await settle();
    receive(
      parseBusFrame({
        v: 1,
        topic: "_bus",
        type: "topic_error",
        payload: { ...chat, code: "not_found", request_id: 1 },
      }),
    );
    await settle();
    ack(2, 1);
    expect(observer.topicError).toHaveBeenCalledExactlyOnceWith(
      topicKeyId(chat),
      expect.objectContaining({ code: "not_found", status: 404 }),
    );
    client.reset(chat);
    await settle();
    expect(controls[2]).toEqual({
      connection_id: "connection",
      request_id: 3,
      replace: [chat],
    });
    ack(3, 2);
    receive(topicFrame(chat, "snapshot", "0", 2));
    await settle();
    expect(controls).toHaveLength(3);
    expect(observer.frame).toHaveBeenCalledTimes(1);
    client.stop();
  });
});
