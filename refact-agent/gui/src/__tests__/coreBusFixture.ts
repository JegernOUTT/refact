import { http, HttpResponse } from "msw";
import { MAX_RECORD_BYTES } from "../services/refact/eventBus/protocol";
import { chunkSnapshot } from "./snapshotChunkFixture";
import type {
  ControlRequest,
  ErrorCode,
  Scope,
  ScopeSelectors,
  Topic,
  TopicKey,
} from "../services/refact/eventBus/protocol";

type Projection = {
  topic: Topic;
  type?: "snapshot" | "delta" | "unavailable";
  payload: unknown;
  chatId?: string;
  epoch?: string;
} & ScopeSelectors;

export function coreBusFixture(
  initial: Projection[] = [],
  projectSnapshot?: (
    key: TopicKey,
  ) => Projection | undefined | Promise<Projection | undefined>,
) {
  const project = "project-test";
  const encoder = new TextEncoder();
  const requests: Request[] = [];
  const controls: ControlRequest[] = [];
  const sessions = new Map<
    string,
    {
      revision: number;
      send: (data: unknown) => void;
      close: () => void;
      keys: Map<string, TopicKey>;
      revoked: Set<string>;
      cursors: Map<string, number>;
    }
  >();
  const idOf = ({
    topic,
    chat_id,
    chatId,
    resource_id,
    variant,
  }: ScopeSelectors & { topic: Topic; chatId?: string }) =>
    JSON.stringify([topic, chat_id ?? chatId, resource_id, variant]);
  function emit(
    session: typeof sessions extends Map<string, infer S> ? S : never,
    frame: Projection,
  ) {
    const { topic, type = "snapshot", payload, epoch = "epoch-test" } = frame;
    const key = idOf(frame);
    const scope: Scope | undefined = session.keys.get(key)?.scope;
    if (!scope) return;
    const seq = (session.cursors.get(key) ?? -1) + 1;
    session.cursors.set(key, seq);
    const meta = {
      topic,
      scope,
      epoch,
      seq: String(seq),
      subscription_revision: session.revision,
    };
    const record = { v: 1, ...meta, type, payload };
    if (
      type === "snapshot" &&
      encoder.encode(JSON.stringify(record)).byteLength > MAX_RECORD_BYTES
    ) {
      for (const chunk of chunkSnapshot(payload, meta)) session.send(chunk);
    } else {
      session.send(record);
    }
  }
  const handlers = [
    http.get("*/v1/event-bus", ({ request }) => {
      requests.push(request);
      const id = `connection-${requests.length}`;
      const body = new ReadableStream<Uint8Array>({
        start(controller) {
          const send = (data: unknown) => {
            if (sessions.has(id))
              controller.enqueue(
                encoder.encode(`data: ${JSON.stringify(data)}\n\n`),
              );
          };
          const close = () => {
            if (!sessions.delete(id)) return;
            controller.close();
          };
          sessions.set(id, {
            revision: 0,
            send,
            close,
            keys: new Map(),
            revoked: new Set(),
            cursors: new Map(),
          });
          request.signal.addEventListener("abort", close, { once: true });
          send({
            v: 1,
            topic: "_bus",
            type: "hello",
            payload: {
              connection_id: id,
              identity: {
                kind: "worker",
                instance_id: "worker-test",
                project_id: project,
              },
              heartbeat_interval_ms: 15000,
              heartbeat_deadline_ms: 45000,
            },
          });
        },
        cancel() {
          sessions.delete(id);
        },
      });
      return new HttpResponse(body, {
        headers: { "Content-Type": "text/event-stream" },
      });
    }),
    http.post("*/v1/event-bus/control", async ({ request }) => {
      const control = (await request.json()) as ControlRequest;
      controls.push(control);
      const session = sessions.get(control.connection_id);
      if (!session) return new HttpResponse(null, { status: 404 });
      const requested = new Map<string, TopicKey>();
      if (control.replace) {
        const next = new Map<string, TopicKey>();
        for (const { topic, scope, cursor } of control.replace) {
          if (scope.kind !== "project" || scope.project_id !== project)
            continue;
          const key = idOf({ topic, ...scope });
          const revoked = session.revoked.delete(key);
          const previous = revoked ? undefined : session.keys.get(key);
          const interest = previous ?? { topic, scope };
          next.set(key, interest);
          if (!previous) {
            if (cursor && !revoked)
              session.cursors.set(key, Number(cursor.seq));
            else requested.set(key, interest);
          }
        }
        session.keys = next;
      }
      for (const { topic, scope } of control.reset ?? []) {
        if (scope.kind === "project" && scope.project_id === project) {
          const id = idOf({ topic, ...scope });
          const interest = session.keys.get(id);
          if (interest) requested.set(id, interest);
        }
      }
      const ack = {
        request_id: control.request_id,
        subscription_revision: ++session.revision,
      };
      session.send({
        v: 1,
        topic: "_bus",
        type: "subscription_ack",
        payload: ack,
      });
      for (const [id, key] of requested) {
        const frames = initial.filter((frame) => idOf(frame) === id);
        if (frames.length > 0) {
          for (const frame of frames) emit(session, frame);
        } else if (projectSnapshot) {
          const projection = projectSnapshot(key);
          const sendSnapshot = (value: Projection | undefined) => {
            if (value && idOf(value) === id && session.keys.get(id) === key)
              emit(session, value);
          };
          if (projection instanceof Promise) {
            void projection.then(sendSnapshot);
          } else {
            sendSnapshot(projection);
          }
        }
      }
      return HttpResponse.json(ack);
    }),
  ];
  return {
    send: (frame: unknown) => {
      for (const session of sessions.values()) session.send(frame);
    },
    handlers,
    requests,
    controls,
    push: (frame: Projection) => {
      for (const session of sessions.values()) emit(session, frame);
    },
    heartbeat: () => {
      for (const session of sessions.values())
        session.send({ v: 1, topic: "_bus", type: "heartbeat", payload: {} });
    },
    topicError: (
      topic: Topic,
      code: ErrorCode,
      variant?: string,
      chatId?: string,
    ) => {
      const id = idOf({ topic, variant, chatId });
      for (const session of sessions.values()) {
        const key = session.keys.get(id);
        if (key) {
          if (code === "revoked") session.revoked.add(id);
          session.send({
            v: 1,
            topic: "_bus",
            type: "topic_error",
            payload: { ...key, code },
          });
        }
      }
    },
    close: () => {
      for (const session of sessions.values()) session.close();
    },
  };
}
