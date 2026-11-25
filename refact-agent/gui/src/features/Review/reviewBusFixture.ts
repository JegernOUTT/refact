import {
  topicKeyId,
  type BusFrame,
  type ControlRequest,
  type TopicKey,
} from "../../services/refact/eventBus/protocol";

export function reviewBusFixture(resolve: (key: TopicKey) => unknown) {
  const project = "project-review-fixture";
  const encoder = new TextEncoder();
  const requests: Request[] = [];
  const controls: ControlRequest[] = [];
  const sequences = new Map<string, number>();
  let sink: ReadableStreamDefaultController<Uint8Array> | undefined;
  let keys = new Map<string, TopicKey>();
  let revision = 0;
  let offline = false;
  let instance = "review-worker";
  let heldControl: Promise<void> | undefined;
  const send = (frame: BusFrame) =>
    sink?.enqueue(encoder.encode(`data: ${JSON.stringify(frame)}\n\n`));
  const snapshot = (key: TopicKey, payload: unknown) => {
    const id = topicKeyId(key);
    const seq = (sequences.get(id) ?? 0) + 1;
    sequences.set(id, seq);
    send({
      ...key,
      v: 1,
      type: "snapshot",
      epoch: "review-fixture",
      seq: String(seq),
      subscription_revision: revision,
      payload,
    });
  };
  const push = () => {
    for (const key of keys.values()) {
      const payload = resolve(key);
      if (payload !== undefined) snapshot(key, payload);
    }
  };
  return {
    requests,
    controls,
    push,
    holdNextControl: () => {
      let release: (() => void) | undefined;
      heldControl = new Promise<void>((resolve) => {
        release = resolve;
      });
      return () => release?.();
    },
    heartbeat: () =>
      send({ v: 1, topic: "_bus", type: "heartbeat", payload: {} }),
    disconnect: () => {
      offline = true;
      sink?.close();
      sink = undefined;
    },
    recover: (worker = instance) => {
      instance = worker;
      offline = false;
    },
    revoke: (resourceId: string, filter?: (key: TopicKey) => boolean) => {
      for (const [id, key] of keys) {
        if (
          key.scope.kind !== "project" ||
          key.scope.resource_id !== resourceId ||
          (filter && !filter(key))
        )
          continue;
        send({
          v: 1,
          topic: "_bus",
          type: "topic_error",
          payload: { ...key, code: "revoked" },
        });
        keys.delete(id);
      }
    },
    open: (request: Request) => {
      requests.push(request);
      if (offline) return new Response(null, { status: 503 });
      const connectionId = `review-${requests.length}`;
      keys = new Map();
      revision = 0;
      return new Response(
        new ReadableStream<Uint8Array>({
          start(controller) {
            sink = controller;
            request.signal.addEventListener(
              "abort",
              () => {
                if (sink === controller) {
                  sink.close();
                  sink = undefined;
                }
              },
              { once: true },
            );
            send({
              v: 1,
              topic: "_bus",
              type: "hello",
              payload: {
                connection_id: connectionId,
                identity: {
                  kind: "worker",
                  instance_id: instance,
                  project_id: project,
                },
                heartbeat_interval_ms: 15000,
                heartbeat_deadline_ms: 45000,
              },
            });
          },
          cancel() {
            sink = undefined;
          },
        }),
        { headers: { "Content-Type": "text/event-stream" } },
      );
    },
    control: async (request: Request) => {
      const control = (await request.json()) as ControlRequest;
      controls.push(control);
      const hold = heldControl;
      heldControl = undefined;
      if (hold) await hold;
      const ack = {
        request_id: control.request_id,
        subscription_revision: ++revision,
      };
      const requested = new Map<string, TopicKey>();
      if (control.replace) {
        const previous = keys;
        keys = new Map(
          control.replace.map(({ topic, scope, cursor }) => {
            const key = { topic, scope };
            const id = topicKeyId(key);
            if (!previous.has(id) && (!cursor || !sequences.has(id)))
              requested.set(id, key);
            return [id, key];
          }),
        );
      }
      for (const key of control.reset ?? [])
        requested.set(topicKeyId(key), key);
      send({ v: 1, topic: "_bus", type: "subscription_ack", payload: ack });
      for (const key of requested.values()) {
        const payload = resolve(key);
        if (payload !== undefined) snapshot(key, payload);
      }
      return Response.json(ack);
    },
  };
}
