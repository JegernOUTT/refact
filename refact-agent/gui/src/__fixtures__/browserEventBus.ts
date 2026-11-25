import { http, HttpResponse } from "msw";
import { afterEach, vi } from "vitest";
import { updateConfig } from "../features/Config/configSlice";
import type { AppStore } from "../app/store";
import type { ProjectBrowserFrame } from "../services/refact/browser";
import {
  topicKeyId,
  type ControlRequest,
  type ErrorCode,
  type TopicKey,
} from "../services/refact/eventBus/protocol";
import { startEventBus, stopEventBus } from "../services/refact/eventBus/store";
import { server } from "../utils/mockServer";

export const browserTestProjectId = "test-project";
const stores = new Set<AppStore>();
afterEach(() => {
  for (const store of stores) store.dispatch(stopEventBus());
  stores.clear();
});

export const browserStatusKey: TopicKey = {
  topic: "browser.status",
  scope: { kind: "project", project_id: browserTestProjectId },
};

export function browserResourceKey(
  topic: "browser.frame" | "browser.selection",
  resource_id: string,
): TopicKey {
  return {
    topic,
    scope: { kind: "project", project_id: browserTestProjectId, resource_id },
  };
}

type Published =
  | { type: "snapshot" | "unavailable" | "gap"; payload: unknown }
  | { type: "topic_error"; code: ErrorCode };

export function browserEventBus(initialStatus?: unknown) {
  const opens: string[] = [];
  const controls: ControlRequest[] = [];
  const desired = new Map<string, TopicKey>();
  const snapshots = new Map<string, Published>();
  const sequences = new Map<string, number>();
  const encoder = new TextEncoder();
  let revision = 0;
  let stream: ReadableStreamDefaultController<Uint8Array> | undefined;

  const send = (frame: unknown) => {
    stream?.enqueue(encoder.encode(`data: ${JSON.stringify(frame)}\n\n`));
  };
  const publish = (key: TopicKey, event: Published) => {
    const id = topicKeyId(key);
    if (!desired.has(id)) return;
    if (key.topic === "browser.frame") snapshots.delete(id);
    if (event.type === "topic_error") {
      send({
        v: 1,
        topic: "_bus",
        type: "topic_error",
        payload: { ...key, code: event.code },
      });
      return;
    }
    const seq = (sequences.get(id) ?? 0) + 1;
    sequences.set(id, seq);
    send({
      v: 1,
      ...key,
      epoch: "test-epoch",
      seq: String(seq),
      subscription_revision: revision,
      ...event,
    });
  };
  const update = (key: TopicKey, event: Published) => {
    snapshots.set(topicKeyId(key), event);
    publish(key, event);
  };
  if (initialStatus !== undefined)
    update(browserStatusKey, { type: "snapshot", payload: initialStatus });

  server.use(
    http.get("*/v1/event-bus", ({ request }) => {
      opens.push(request.url);
      desired.clear();
      revision = 0;
      const body = new ReadableStream<Uint8Array>({
        start(controller) {
          stream = controller;
          send({
            v: 1,
            topic: "_bus",
            type: "hello",
            payload: {
              connection_id: `browser-test-${opens.length}`,
              identity: {
                kind: "worker",
                instance_id: "browser-test",
                project_id: browserTestProjectId,
              },
              heartbeat_interval_ms: 15000,
              heartbeat_deadline_ms: 45000,
            },
          });
          request.signal.addEventListener(
            "abort",
            () => {
              if (stream !== controller) return;
              stream = undefined;
              controller.close();
            },
            { once: true },
          );
        },
        cancel() {
          stream = undefined;
        },
      });
      return new HttpResponse(body, {
        headers: { "Content-Type": "text/event-stream" },
      });
    }),
    http.post(
      "*/v1/event-bus/ack",
      () => new HttpResponse(null, { status: 204 }),
    ),
    http.post("*/v1/event-bus/control", async ({ request }) => {
      const control = (await request.json()) as ControlRequest;
      controls.push(control);
      const added: TopicKey[] = [];
      if (control.replace) {
        const next = new Map<string, TopicKey>();
        for (const { topic, scope } of control.replace) {
          const key = { topic, scope };
          const id = topicKeyId(key);
          if (!desired.has(id)) added.push(key);
          next.set(id, key);
        }
        desired.clear();
        next.forEach((key, id) => desired.set(id, key));
      }
      const ack = {
        request_id: control.request_id,
        subscription_revision: ++revision,
      };
      send({ v: 1, topic: "_bus", type: "subscription_ack", payload: ack });
      for (const key of [...added, ...(control.reset ?? [])]) {
        const event = snapshots.get(topicKeyId(key));
        if (event) publish(key, event);
      }
      return HttpResponse.json(ack);
    }),
  );
  return {
    start(store: AppStore) {
      stores.add(store);
      store.dispatch(
        updateConfig({ host: "web", lspUrl: "http://localhost:3001" }),
      );
      store.dispatch(startEventBus());
    },
    opens,
    controls,
    disconnect() {
      stream?.close();
      stream = undefined;
    },
    has: (key: TopicKey) => desired.has(topicKeyId(key)),
    heartbeat: () =>
      send({ v: 1, topic: "_bus", type: "heartbeat", payload: {} }),
    snapshot: (key: TopicKey, payload: unknown) =>
      update(key, { type: "snapshot", payload }),
    status: (payload: unknown) =>
      update(browserStatusKey, { type: "snapshot", payload }),
    frame: (payload: ProjectBrowserFrame) =>
      update(browserResourceKey("browser.frame", payload.tab_id), {
        type: "snapshot",
        payload,
      }),
    unavailable: (key: TopicKey) =>
      update(key, { type: "unavailable", payload: { code: "unavailable" } }),
    gap: (key: TopicKey) =>
      publish(key, { type: "gap", payload: { reason: "source_lag" } }),
    topicError: (key: TopicKey, code: ErrorCode) =>
      update(key, { type: "topic_error", code }),
  };
}

export function browserFrame(
  overrides: Partial<ProjectBrowserFrame> = {},
): ProjectBrowserFrame {
  return {
    runtime_id: "runtime-a",
    tab_id: "tab-b",
    mime: "image/jpeg",
    url: "https://example.test/b",
    title: "Example B",
    width: 600,
    height: 300,
    viewport: { width: 800, height: 400, device_scale_factor: 1 },
    spatial_input: true,
    spatial_revision: "1",
    data: "/9j/2Q==",
    ...overrides,
  };
}

export function mockFrameDecoder() {
  let id = 0;
  const create = vi
    .spyOn(URL, "createObjectURL")
    .mockImplementation(() => `blob:http://localhost/frame-${++id}`);
  const revoke = vi
    .spyOn(URL, "revokeObjectURL")
    .mockImplementation(() => undefined);
  const decode = vi
    .spyOn(HTMLImageElement.prototype, "decode")
    .mockResolvedValue(undefined);
  vi.spyOn(HTMLImageElement.prototype, "naturalWidth", "get").mockReturnValue(
    600,
  );
  vi.spyOn(HTMLImageElement.prototype, "naturalHeight", "get").mockReturnValue(
    300,
  );
  return { create, revoke, decode };
}
