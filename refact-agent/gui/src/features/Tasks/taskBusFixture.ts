import { http, HttpResponse } from "msw";
import type {
  ControlRequest,
  Scope,
  TopicKey,
  ScopeSelectors,
  Topic,
} from "../../services/refact/eventBus/protocol";

export type TaskTestProjection = {
  topic: Topic;
  type?: "snapshot" | "delta" | "unavailable";
  payload: unknown;
  epoch?: string;
} & ScopeSelectors;
export function taskBusFixture(
  resolveProjection: (
    key: TopicKey,
  ) => TaskTestProjection | undefined | Promise<TaskTestProjection | undefined>,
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
      keys: Set<string>;
      cursors: Map<string, number>;
    }
  >();
  const idOf = ({
    topic,
    chat_id,
    resource_id,
    variant,
  }: ScopeSelectors & { topic: string }) =>
    JSON.stringify([topic, chat_id, resource_id, variant]);
  function emit(
    session: typeof sessions extends Map<string, infer S> ? S : never,
    frame: TaskTestProjection,
  ) {
    const {
      topic,
      type = "snapshot",
      payload,
      variant,
      chat_id,
      resource_id,
      epoch = "epoch-test",
    } = frame;
    const key = idOf(frame);
    if (!session.keys.has(key)) return;
    const scope: Scope = {
      kind: "project",
      project_id: project,
      ...(variant === undefined ? {} : { variant }),
      ...(chat_id === undefined ? {} : { chat_id }),
      ...(resource_id === undefined ? {} : { resource_id }),
    };
    const seq = (session.cursors.get(key) ?? -1) + 1;
    session.cursors.set(key, seq);
    session.send({
      v: 1,
      topic,
      type,
      payload,
      scope,
      epoch,
      seq: String(seq),
      subscription_revision: session.revision,
    });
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
            keys: new Set(),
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
        const next = new Set<string>();
        for (const { topic, scope, cursor } of control.replace) {
          if (scope.kind !== "project") continue;
          const key = idOf({ topic, ...scope });
          next.add(key);
          if (!session.keys.has(key) && !cursor)
            requested.set(key, { topic, scope });
          if (cursor) session.cursors.set(key, Number(cursor.seq));
        }
        session.keys = next;
      }
      for (const { topic, scope } of control.reset ?? []) {
        if (scope.kind === "project")
          requested.set(idOf({ topic, ...scope }), { topic, scope });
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
      for (const key of requested.values()) {
        const frame = resolveProjection(key);
        if (frame instanceof Promise) {
          void frame.then((update) => {
            if (update) emit(session, update);
          });
        } else if (frame) {
          emit(session, frame);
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
    push: (frame: TaskTestProjection) => {
      for (const session of sessions.values()) emit(session, frame);
    },
    close: () => {
      for (const session of sessions.values()) session.close();
    },
  };
}
