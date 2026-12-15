import type { AppStore } from "../../src/app/store";
import {
  MAX_RECORD_BYTES,
  topicKeyId,
  type ControlRequest,
  type TopicKey,
} from "../../src/services/refact/eventBus/protocol";
import { chunkSnapshot } from "../../src/__tests__/snapshotChunkFixture";
import { startEventBus } from "../../src/services/refact/eventBus/store";

/** A fetch-level event bus for fixture pages: status and frames are pushed as bus snapshots. */
export function fakeEventBus(
  projectId: string,
  options: {
    onFrameInterest?: (tabId: string) => void;
    readSnapshot?: (key: TopicKey) => unknown;
  } = {},
) {
  const encoder = new TextEncoder();
  const desired = new Map<string, TopicKey>();
  const snapshots = new Map<string, unknown>();
  const sequences = new Map<string, number>();
  const streams = new Set<ReadableStreamDefaultController<Uint8Array>>();
  let revision = 0;
  let connections = 0;

  const send = (frame: unknown) => {
    const bytes = encoder.encode(`data: ${JSON.stringify(frame)}\n\n`);
    for (const stream of streams) stream.enqueue(bytes);
  };
  const publish = (
    key: TopicKey,
    payload: unknown,
    type: "snapshot" | "unavailable" = "snapshot",
  ) => {
    const id = topicKeyId(key);
    if (!desired.has(id)) return;
    const seq = (sequences.get(id) ?? 0) + 1;
    sequences.set(id, seq);
    const meta = {
      ...key,
      epoch: "fixture-epoch",
      seq: String(seq),
      subscription_revision: revision,
    };
    const frame = { v: 1, ...meta, type, payload };
    if (
      type === "snapshot" &&
      encoder.encode(JSON.stringify(frame)).byteLength > MAX_RECORD_BYTES
    ) {
      for (const part of chunkSnapshot(payload, meta)) send(part);
    } else {
      send(frame);
    }
  };
  const snapshot = (key: TopicKey, payload: unknown) => {
    snapshots.set(topicKeyId(key), payload);
    publish(key, payload);
  };
  const statusKey: TopicKey = {
    topic: "browser.status",
    scope: { kind: "project", project_id: projectId },
  };
  const frameKey = (tabId: string): TopicKey => ({
    topic: "browser.frame",
    scope: { kind: "project", project_id: projectId, resource_id: tabId },
  });

  const open = (signal: AbortSignal) => {
    connections += 1;
    desired.clear();
    revision = 0;
    let current: ReadableStreamDefaultController<Uint8Array> | undefined;
    const body = new ReadableStream<Uint8Array>({
      start(controller) {
        current = controller;
        streams.add(controller);
        send({
          v: 1,
          topic: "_bus",
          type: "hello",
          payload: {
            connection_id: `fixture-${connections}`,
            identity: {
              kind: "worker",
              instance_id: "fixture",
              project_id: projectId,
            },
            heartbeat_interval_ms: 15000,
            heartbeat_deadline_ms: 45000,
          },
        });
        signal.addEventListener(
          "abort",
          () => {
            streams.delete(controller);
            try {
              controller.close();
            } catch {
              return;
            }
          },
          { once: true },
        );
      },
      cancel() {
        if (current) streams.delete(current);
      },
    });
    return new Response(body, {
      headers: { "Content-Type": "text/event-stream" },
    });
  };

  const control = async (request: Request) => {
    const body = (await request.json()) as ControlRequest;
    const added: TopicKey[] = [];
    if (body.replace) {
      const next = new Map<string, TopicKey>();
      for (const { topic, scope } of body.replace) {
        const key = { topic, scope };
        const id = topicKeyId(key);
        if (!desired.has(id)) added.push(key);
        next.set(id, key);
      }
      desired.clear();
      next.forEach((key, id) => desired.set(id, key));
    }
    const ack = {
      request_id: body.request_id,
      subscription_revision: ++revision,
    };
    send({ v: 1, topic: "_bus", type: "subscription_ack", payload: ack });
    for (const key of added)
      if (key.topic === "browser.frame" && key.scope.kind === "project")
        options.onFrameInterest?.(key.scope.resource_id ?? "");
    for (const key of [...added, ...(body.reset ?? [])]) {
      const id = topicKeyId(key);
      const payload = snapshots.has(id)
        ? snapshots.get(id)
        : options.readSnapshot?.(key);
      if (payload !== undefined) publish(key, payload);
    }
    return Response.json(ack);
  };

  return {
    /** Answers the bus routes of `request`, or undefined for any other path. */
    handle(request: Request): Promise<Response> | Response | undefined {
      const path = new URL(request.url).pathname;
      if (path === "/v1/event-bus" && request.method === "GET")
        return open(request.signal);
      if (path === "/v1/event-bus/control") return control(request);
      if (path === "/v1/event-bus/ack")
        return new Response(null, { status: 204 });
      return undefined;
    },
    start(store: AppStore) {
      store.dispatch(startEventBus());
    },
    snapshot,
    status: (payload: unknown) => snapshot(statusKey, payload),
    frame: (tabId: string, payload: unknown) =>
      snapshot(frameKey(tabId), payload),
    unavailableFrame(tabId: string) {
      const key = frameKey(tabId);
      snapshots.delete(topicKeyId(key));
      publish(key, { code: "unavailable" }, "unavailable");
    },
    watching: (tabId: string) => desired.has(topicKeyId(frameKey(tabId))),
  };
}

/** Base64 of `bytes`, as a bus frame payload carries its image. */
export function frameData(bytes: Uint8Array): string {
  let binary = "";
  for (const byte of bytes) binary += String.fromCharCode(byte);
  return btoa(binary);
}
