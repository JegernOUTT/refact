import { afterEach, describe, expect, it, vi } from "vitest";
import { EventBusClient, FRAME_ACK_TIMEOUT_MS } from "./client";
import {
  encodeControl,
  encodeFrameAck,
  parseBusFrame,
  type BusFrame,
  type ControlRequest,
  type FrameAck,
  type ProjectionFrame,
  type TopicKey,
} from "./protocol";
import { fetchBusTransport, type BusTransport } from "./transport";

const scope = { kind: "project", project_id: "test" } as const;
const frameKey: TopicKey = {
  topic: "browser.frame",
  scope: { ...scope, resource_id: "tab-a" },
};
const statusKey: TopicKey = { topic: "browser.status", scope };

const record = (
  key: TopicKey,
  type: string,
  seq: string,
  payload: unknown = { seq },
  subscription_revision = 1,
) =>
  parseBusFrame({
    v: 1,
    ...key,
    epoch: "e",
    seq,
    subscription_revision,
    type,
    payload,
  });

async function settle() {
  for (let i = 0; i < 6; i++) await Promise.resolve();
}

type PendingAck = {
  ack: FrameAck;
  signal: AbortSignal;
  resolve: () => void;
  reject: (error: unknown) => void;
};

function harness(withAck: boolean) {
  let receive: (frame: BusFrame) => void = () => {
    throw new Error("No stream");
  };
  const controls: ControlRequest[] = [];
  const acks: PendingAck[] = [];
  const order: string[] = [];
  const transport: BusTransport = {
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
  if (withAck)
    transport.ack = vi.fn<NonNullable<BusTransport["ack"]>>(
      (ack, signal) =>
        new Promise<void>((resolve, reject) => {
          order.push(`ack:${ack.seq}`);
          acks.push({ ack, signal, resolve, reject });
        }),
    );
  const observer = {
    status: vi.fn(),
    hello: vi.fn(),
    frame: vi.fn((_id: string, frame: ProjectionFrame) => {
      order.push(`frame:${frame.seq}`);
    }),
    invalidate: vi.fn(),
    topicError: vi.fn(),
    refreshing: vi.fn(),
  };
  const client = new EventBusClient(transport, observer, () => 0);
  const subscribe = async (keys: TopicKey[]) => {
    client.replace(keys);
    client.start();
    receive(
      parseBusFrame({
        v: 1,
        topic: "_bus",
        type: "hello",
        payload: {
          connection_id: "conn",
          identity: { kind: "worker", instance_id: "w", project_id: "test" },
          heartbeat_interval_ms: 15000,
          heartbeat_deadline_ms: 45000,
        },
      }),
    );
    await settle();
    receive(
      parseBusFrame({
        v: 1,
        topic: "_bus",
        type: "subscription_ack",
        payload: { request_id: 1, subscription_revision: 1 },
      }),
    );
  };
  return {
    client,
    observer,
    controls,
    acks,
    order,
    subscribe,
    receive: (frame: BusFrame) => receive(frame),
  };
}

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe("browser.frame credits", () => {
  it("requests one credit for frame interests only when the transport can ack", async () => {
    const credited = harness(true);
    await credited.subscribe([frameKey, statusKey]);
    expect(credited.controls[0]?.replace).toEqual([
      { ...frameKey, credits: 1 },
      { ...statusKey },
    ]);
    expect(credited.controls[0]?.replace?.[1]).not.toHaveProperty("credits");
    credited.client.stop();

    const relayed = harness(false);
    await relayed.subscribe([frameKey, statusKey]);
    for (const interest of relayed.controls[0]?.replace ?? [])
      expect(interest).not.toHaveProperty("credits");
    relayed.receive(record(frameKey, "snapshot", "1"));
    expect(relayed.observer.frame).toHaveBeenCalledTimes(1);
    relayed.client.stop();
  });

  it("acks a frame snapshot before handing it to the consumer and never acks other topics", async () => {
    const h = harness(true);
    await h.subscribe([frameKey, statusKey]);
    h.receive(record(statusKey, "snapshot", "1"));
    h.receive(record(frameKey, "snapshot", "7"));
    expect(h.acks.map(({ ack }) => ack)).toEqual([
      { connection_id: "conn", ...frameKey, seq: "7" },
    ]);
    expect(h.order.filter((entry) => entry !== "frame:1")).toEqual([
      "ack:7",
      "frame:7",
    ]);
    h.client.stop();
  });

  it("acks a chunked frame once, after its last chunk", async () => {
    const h = harness(true);
    await h.subscribe([frameKey]);
    const bytes = btoa(JSON.stringify({ seq: "3" }));
    h.receive(
      record(frameKey, "snapshot_begin", "3", {
        encoding: "base64-json",
        byte_length: atob(bytes).length,
        chunk_count: 1,
      }),
    );
    h.receive(
      record(frameKey, "snapshot_chunk", "3", { index: 0, data: bytes }),
    );
    expect(h.acks).toHaveLength(0);
    h.receive(record(frameKey, "snapshot_end", "3", { chunk_count: 1 }));
    expect(h.acks.map(({ ack }) => ack.seq)).toEqual(["3"]);
    expect(h.order).toEqual(["ack:3", "frame:3"]);
    h.client.stop();
  });

  it("acks a frame from an older subscription revision without delivering it", async () => {
    const h = harness(true);
    await h.subscribe([frameKey]);
    h.client.replace([frameKey, statusKey]);
    await settle();
    expect(h.controls.at(-1)?.request_id).toBe(2);
    h.receive(
      parseBusFrame({
        v: 1,
        topic: "_bus",
        type: "subscription_ack",
        payload: { request_id: 2, subscription_revision: 2 },
      }),
    );
    h.receive(record(frameKey, "snapshot", "8", { seq: "8" }, 1));
    const bytes = btoa(JSON.stringify({ seq: "9" }));
    h.receive(
      record(
        frameKey,
        "snapshot_begin",
        "9",
        {
          encoding: "base64-json",
          byte_length: atob(bytes).length,
          chunk_count: 1,
        },
        1,
      ),
    );
    h.receive(
      record(frameKey, "snapshot_chunk", "9", { index: 0, data: bytes }, 1),
    );
    h.receive(record(frameKey, "snapshot_end", "9", { chunk_count: 1 }, 1));
    expect(h.acks.map(({ ack }) => ack)).toEqual([
      { connection_id: "conn", ...frameKey, seq: "8" },
      { connection_id: "conn", ...frameKey, seq: "9" },
    ]);
    expect(h.observer.frame).not.toHaveBeenCalled();
    h.receive(record(frameKey, "snapshot", "10", { seq: "10" }, 2));
    expect(h.acks.map(({ ack }) => ack.seq)).toEqual(["8", "9", "10"]);
    expect(h.order.filter((entry) => entry.startsWith("frame:"))).toEqual([
      "frame:10",
    ]);
    h.client.stop();
  });

  it("keeps at most four acks in flight and sends only the newest unacked frame when a slot frees", async () => {
    const h = harness(true);
    await h.subscribe([frameKey]);
    for (let seq = 1; seq <= 7; seq++)
      h.receive(record(frameKey, "snapshot", String(seq)));
    expect(h.acks.map(({ ack }) => ack.seq)).toEqual(["1", "2", "3", "4"]);
    expect(h.observer.frame).toHaveBeenCalledTimes(7);
    h.acks[0]?.resolve();
    await settle();
    expect(h.acks.map(({ ack }) => ack.seq)).toEqual(["1", "2", "3", "4", "7"]);
    h.acks[1]?.reject(new Error("lost"));
    await settle();
    expect(h.acks).toHaveLength(5);
    expect(h.observer.status).not.toHaveBeenCalledWith(
      "reconnecting",
      expect.anything(),
    );
    h.client.stop();
  });

  it("gives every ack its own five second timeout", async () => {
    vi.useFakeTimers();
    const h = harness(true);
    await h.subscribe([frameKey]);
    for (let seq = 1; seq <= 5; seq++)
      h.receive(record(frameKey, "snapshot", String(seq)));
    const first = h.acks.map(({ signal }) => signal);
    expect(first).toHaveLength(4);
    vi.advanceTimersByTime(FRAME_ACK_TIMEOUT_MS - 1);
    expect(first.some((signal) => signal.aborted)).toBe(false);
    vi.advanceTimersByTime(1);
    expect(first.every((signal) => signal.aborted)).toBe(true);
    for (const pending of h.acks.slice(0, 4))
      pending.reject(new DOMException("aborted", "AbortError"));
    await settle();
    expect(h.acks.map(({ ack }) => ack.seq)).toEqual(["1", "2", "3", "4", "5"]);
    expect(h.acks[4]?.signal.aborted).toBe(false);
    h.client.stop();
  });
});

describe("frame ack wire", () => {
  it("validates credits and ack bodies", () => {
    const control =
      (credits: number, key = frameKey) =>
      () =>
        encodeControl({
          connection_id: "c",
          request_id: 1,
          replace: [{ ...key, credits }],
        });
    expect(JSON.parse(control(4)())).toMatchObject({
      replace: [{ credits: 4 }],
    });
    expect(control(0)).toThrow();
    expect(control(5)).toThrow();
    expect(control(1, statusKey)).toThrow();
    expect(() =>
      encodeFrameAck({ connection_id: "c", ...statusKey, seq: "1" }),
    ).toThrow();
    expect(() =>
      encodeFrameAck({ connection_id: "c", ...frameKey, seq: "01" }),
    ).toThrow();
  });

  it("posts acks next to the stream endpoint", async () => {
    const fetch = vi.fn((_url: string, _init: RequestInit) =>
      Promise.resolve(new Response(null, { status: 204 })),
    );
    vi.stubGlobal("fetch", fetch);
    const transport = fetchBusTransport(
      "http://127.0.0.1:8001/v1/event-bus",
      "key",
    );
    const signal = new AbortController().signal;
    await transport.ack?.(
      { connection_id: "c", ...frameKey, seq: "9" },
      signal,
    );
    const [url, init] = fetch.mock.calls[0] ?? [];
    expect(url).toBe("http://127.0.0.1:8001/v1/event-bus/ack");
    expect(init).toMatchObject({
      method: "POST",
      signal,
      headers: {
        Authorization: "Bearer key",
        "Content-Type": "application/json",
      },
    });
    expect(JSON.parse(String(init.body))).toEqual({
      connection_id: "c",
      ...frameKey,
      seq: "9",
    });
  });
});
