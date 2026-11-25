import { http, HttpResponse } from "msw";
import type { AppStore } from "../../app/store";
import { sseWire } from "../../__tests__/chatBusFixture";
import type {
  BusFrame,
  ControlRequest,
  TopicKey,
} from "../../services/refact/eventBus/protocol";
import { startEventBus } from "../../services/refact/eventBus/store";
import { server } from "../../utils/mockServer";
import { isAppRecord } from "../../services/refact/apps";
import type { AppViewEvent } from "./appViewsBus";

export const emptyViews = { views: [], events: [], sources: [] };
export const appViews = (
  events: AppViewEvent[] = [],
  sources: unknown[] = [],
  views: unknown[] = [],
) => ({ events, sources, views });

export function appViewsBusFixture(
  catalog: () => unknown,
  admitViews = true,
  hostSnapshot: unknown = emptyViews,
) {
  const controls: ControlRequest[] = [];
  const encoder = new TextEncoder();
  const requests: Request[] = [];
  let sink: ReadableStreamDefaultController<Uint8Array> | undefined;
  let revision = 0;
  const cursors = new Map<string, number>();
  const currentViews = new Map<string, unknown[]>();
  let keys: TopicKey[] = [];
  const send = (frame: BusFrame) =>
    sink?.enqueue(encoder.encode(sseWire(frame)));
  const push = (
    key: TopicKey,
    payload: unknown,
    type: "snapshot" | "delta" = "snapshot",
  ) => {
    const id = JSON.stringify(key);
    const seq = (cursors.get(id) ?? -1) + 1;
    cursors.set(id, seq);
    send({
      ...key,
      v: 1,
      epoch: `epoch-${requests.length}`,
      seq: String(seq),
      subscription_revision: revision,
      type,
      payload,
    });
  };
  const viewsKey = (chatId?: string, targeted = true) =>
    keys.find(
      (key) =>
        key.topic === "apps.views" &&
        key.scope.kind === "project" &&
        key.scope.chat_id === chatId &&
        Boolean(key.scope.variant) === targeted,
    );
  server.use(
    http.get("*/v1/event-bus", ({ request }) => {
      requests.push(request);
      keys = [];
      currentViews.clear();
      revision = 0;
      return new HttpResponse(
        new ReadableStream<Uint8Array>({
          start(controller) {
            sink = controller;
            send({
              v: 1,
              topic: "_bus",
              type: "hello",
              payload: {
                connection_id: `connection-${requests.length}`,
                identity: {
                  kind: "worker",
                  instance_id: "worker-test",
                  project_id: "project-test",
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
    }),
    http.post("*/v1/event-bus/control", async ({ request }) => {
      const body = (await request.json()) as ControlRequest;
      controls.push(body);
      const previous = keys;
      if (body.replace)
        keys = body.replace.map(({ topic, scope }) => ({ topic, scope }));
      const ack = {
        request_id: body.request_id,
        subscription_revision: ++revision,
      };
      send({ v: 1, topic: "_bus", type: "subscription_ack", payload: ack });
      for (const key of keys) {
        if (
          previous.some(
            (prior) => JSON.stringify(prior) === JSON.stringify(key),
          ) &&
          !body.reset?.some(
            (reset) => JSON.stringify(reset) === JSON.stringify(key),
          )
        )
          continue;
        if (key.topic === "apps.catalog") push(key, catalog());
        if (key.topic === "apps.views" && key.scope.kind === "project") {
          if (!key.scope.variant) push(key, hostSnapshot);
          else if (admitViews) push(key, emptyViews);
        }
      }
      return HttpResponse.json(ack);
    }),
  );
  const pushViews = (payload: unknown, chatId?: string, targeted = true) => {
    const key = viewsKey(chatId, targeted);
    if (!key) throw new Error("Apps view interest missing");
    const id = JSON.stringify(key);
    if (targeted && isAppRecord(payload) && Array.isArray(payload.views)) {
      const rows: unknown[] = payload.views;
      if (rows.length > 0) currentViews.set(id, rows);
      else if (payload !== emptyViews)
        payload = { ...payload, views: currentViews.get(id) ?? [] };
      else currentViews.delete(id);
    }
    push(key, payload);
  };
  const pushOpen = (event: AppViewEvent, chatId?: string) => {
    const key = viewsKey(chatId, false);
    if (!key) throw new Error("Generic Apps view interest missing");
    push(key, event, "delta");
  };
  return {
    controls,
    requests,
    start: (store: AppStore) => store.dispatch(startEventBus()),
    viewInterest: viewsKey,
    pushViews,
    pushOpen,
    pushCatalog: () => {
      const key = keys.find((key) => key.topic === "apps.catalog");
      if (!key) throw new Error("Apps catalog interest missing");
      push(key, catalog());
    },
    heartbeat: () =>
      send({ v: 1, topic: "_bus", type: "heartbeat", payload: {} }),
    close: () => {
      sink?.close();
      sink = undefined;
    },
  };
}
