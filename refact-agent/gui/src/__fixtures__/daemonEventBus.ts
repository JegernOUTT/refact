import { http, HttpResponse } from "msw";
import { afterEach } from "vitest";
import type { AppStore } from "../app/store";
import { updateConfig } from "../features/Config/configSlice";
import {
  topicKeyId,
  type ControlRequest,
  type ErrorCode,
  type Topic,
  type TopicKey,
} from "../services/refact/eventBus/protocol";
import { startEventBus, stopEventBus } from "../services/refact/eventBus/store";
import { server } from "../utils/mockServer";

export function daemonKey(topic: Topic): TopicKey {
  return { topic, scope: { kind: "daemon" } };
}

export function projectKey(
  topic: Topic,
  project_id: string,
  variant?: string,
): TopicKey {
  return {
    topic,
    scope: {
      kind: "project",
      project_id,
      ...(variant === undefined ? {} : { variant }),
    },
  };
}

type Update =
  | { type: "snapshot" | "delta" | "unavailable"; payload: unknown }
  | { type: "topic_error"; code: ErrorCode };

const stores = new Set<AppStore>();
afterEach(() => {
  for (const store of stores) store.dispatch(stopEventBus());
  stores.clear();
});

export function daemonEventBus() {
  const url = new URL("/daemon/v1/event-bus", window.location.href).toString();
  const opens: string[] = [];
  const controls: ControlRequest[] = [];
  const requests: Request[] = [];
  const desired = new Map<string, TopicKey>();
  const snapshots = new Map<string, Update>();
  const sequences = new Map<string, number>();
  const encoder = new TextEncoder();
  let revision = 0;
  let instance = 1;
  let stream: ReadableStreamDefaultController<Uint8Array> | undefined;

  function close() {
    const current = stream;
    stream = undefined;
    current?.close();
  }

  function send(frame: unknown) {
    stream?.enqueue(encoder.encode(`data: ${JSON.stringify(frame)}\n\n`));
  }

  function publish(key: TopicKey, update: Update) {
    const id = topicKeyId(key);
    if (!desired.has(id)) return;
    if (update.type === "topic_error") {
      send({
        v: 1,
        topic: "_bus",
        type: "topic_error",
        payload: { ...key, code: update.code },
      });
      return;
    }
    const seq = (sequences.get(id) ?? 0) + 1;
    sequences.set(id, seq);
    send({
      v: 1,
      ...key,
      epoch: `fixture-${instance}`,
      seq: String(seq),
      subscription_revision: revision,
      ...update,
    });
  }

  function update(key: TopicKey, event: Update) {
    if (event.type !== "delta") snapshots.set(topicKeyId(key), event);
    publish(key, event);
  }

  server.use(
    http.get(url, ({ request }) => {
      requests.push(request);
      opens.push(request.url);
      desired.clear();
      sequences.clear();
      revision = 0;
      const body = new ReadableStream<Uint8Array>({
        start(controller) {
          stream = controller;
          request.signal.addEventListener(
            "abort",
            () => {
              if (stream === controller) close();
            },
            { once: true },
          );
          send({
            v: 1,
            topic: "_bus",
            type: "hello",
            payload: {
              connection_id: `daemon-test-${opens.length}`,
              identity: {
                kind: "daemon",
                instance_id: `daemon-test-${instance}`,
              },
              heartbeat_interval_ms: 15000,
              heartbeat_deadline_ms: 45000,
            },
          });
        },
        cancel() {
          stream = undefined;
        },
      });
      return new HttpResponse(body, {
        headers: { "Content-Type": "text/event-stream" },
      });
    }),
    http.post(`${url}/control`, async ({ request }) => {
      requests.push(request);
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

  const deny = (key: TopicKey, code: ErrorCode = "unauthorized") =>
    update(key, { type: "topic_error", code });

  return {
    opens,
    controls,
    requests,
    close,
    has: (key: TopicKey) => desired.has(topicKeyId(key)),
    heartbeat: () =>
      send({ v: 1, topic: "_bus", type: "heartbeat", payload: {} }),
    restart() {
      instance++;
      close();
    },
    snapshot: (key: TopicKey, payload: unknown) =>
      update(key, { type: "snapshot", payload }),
    delta: (key: TopicKey, payload: unknown) =>
      update(key, { type: "delta", payload }),
    unavailable: (key: TopicKey, payload?: unknown) =>
      update(key, {
        type: "unavailable",
        payload: payload ?? { code: "unavailable" },
      }),
    deny,
    topicError: deny,
    start(store: AppStore) {
      stores.add(store);
      store.dispatch(updateConfig({ host: "web", surface: "dashboard" }));
      store.dispatch(startEventBus());
    },
  };
}
