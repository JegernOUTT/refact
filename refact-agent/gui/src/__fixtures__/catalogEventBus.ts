import { http, HttpResponse } from "msw";
import { server } from "../utils/mockServer";
import wire from "../services/refact/eventBus/event-bus-v1.fixture.json";
import type {
  ControlRequest,
  Identity,
  Topic,
  TopicKey,
} from "../services/refact/eventBus/protocol";

type TopicState = {
  payload: unknown;
  type: "snapshot" | "delta" | "unavailable";
};
const hello = wire.records.find((frame) => frame.type === "hello");
const heartbeat = wire.records.find((frame) => frame.type === "heartbeat");

export function catalogEventBus(
  overrides: Partial<Record<Topic, unknown>> = {},
  options: {
    beforeReset?: () => Promise<void>;
    epoch?: string;
    identity?: Identity;
  } = {},
) {
  let stream: ReadableStreamDefaultController<Uint8Array> | undefined;
  let revision = 0;
  const opens: string[] = [];
  const controls: ControlRequest[] = [];
  const previous = new Map<string, number>();
  const desired = new Map<Topic, TopicKey>();
  const encode = new TextEncoder();

  const send = (frame: unknown) => {
    stream?.enqueue(encode.encode(`data: ${JSON.stringify(frame)}\n\n`));
  };
  const publish = (key: TopicKey, event: TopicState) => {
    const id = JSON.stringify(key);
    const seq = (previous.get(id) ?? -1) + 1;
    previous.set(id, seq);
    send({
      v: 1,
      ...key,
      epoch: options.epoch ?? "catalog-test",
      seq: String(seq),
      subscription_revision: revision,
      ...event,
    });
  };
  const fixturePayload = (topic: Topic): unknown =>
    overrides[topic] ??
    wire.records.find(
      (frame) => frame.topic === topic && frame.type === "snapshot",
    )?.payload;

  server.use(
    http.get("*/v1/event-bus", ({ request }) => {
      opens.push(request.url);
      desired.clear();
      previous.clear();
      revision = 0;
      const body = new ReadableStream<Uint8Array>({
        start(controller) {
          stream = controller;
          send(
            options.identity && hello
              ? {
                  ...hello,
                  payload: { ...hello.payload, identity: options.identity },
                }
              : hello,
          );
          request.signal.addEventListener(
            "abort",
            () => {
              if (stream === controller) {
                stream = undefined;
                controller.close();
              }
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
    http.post("*/v1/event-bus/control", async ({ request }) => {
      const control = (await request.json()) as ControlRequest;
      if (control.reset?.length) await options.beforeReset?.();
      controls.push(control);
      const added: TopicKey[] = [];
      if (control.replace) {
        const next = new Map<Topic, TopicKey>();
        for (const { topic, scope } of control.replace) {
          const key = { topic, scope };
          if (JSON.stringify(desired.get(topic)) !== JSON.stringify(key))
            added.push(key);
          next.set(topic, key);
        }
        desired.clear();
        next.forEach((key, topic) => desired.set(topic, key));
      }
      const ack = {
        request_id: control.request_id,
        subscription_revision: ++revision,
      };
      send({ v: 1, topic: "_bus", type: "subscription_ack", payload: ack });
      for (const key of [...added, ...(control.reset ?? [])]) {
        const payload = fixturePayload(key.topic);
        if (payload !== undefined) publish(key, { type: "snapshot", payload });
      }
      return HttpResponse.json(ack);
    }),
  );

  return {
    opens,
    controls,
    heartbeat: () => send(heartbeat),
    revoke: () =>
      send({
        v: 1,
        topic: "_bus",
        type: "closing",
        payload: { code: "revoked" },
      }),
    update(topic: Topic, payload: unknown, type: TopicState["type"] = "delta") {
      const key = desired.get(topic);
      if (!key) throw new Error(`Topic ${topic} is not subscribed`);
      publish(key, { type, payload });
    },
  };
}
