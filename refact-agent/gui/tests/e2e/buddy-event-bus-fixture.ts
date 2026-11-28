import type { Page } from "@playwright/test";
import type { BuddyTopic } from "../../src/features/Buddy/bus/envelope";
import {
  topicKeyId,
  type BusFrame,
  type ControlRequest,
  type TopicKey,
} from "../../src/services/refact/eventBus/protocol";

export const BUDDY_TOPIC_UNAVAILABLE = { unavailable: true } as const;
type Bodies = Partial<Record<BuddyTopic, Record<string, unknown>>>;

declare global {
  interface Window {
    buddyFixtureBus?: {
      bodies: Bodies;
      controls: ControlRequest[];
      disconnect?: () => void;
      publish?: (topic: BuddyTopic) => void;
    };
  }
}

export async function configureBuddyFixtureBus(
  page: Page,
  bodies: Bodies = {},
  previewProjectId?: string,
) {
  await page.addInitScript(
    ({ bodies, previewProjectId }) => {
      window.buddyFixtureBus = {
        bodies,
        controls: [],
      };
      if (!previewProjectId) return;
      const nativeFetch = window.fetch.bind(window);
      const modulePath = "/tests/e2e/buddy-event-bus-fixture.ts";
      let fixture:
        | Promise<ReturnType<typeof createBuddyFixtureBus>>
        | undefined;
      window.fetch = async (input, init) => {
        const path = new URL(
          input instanceof Request ? input.url : input,
          location.origin,
        ).pathname;
        if (path === "/v1/event-bus" || path === "/v1/event-bus/control") {
          fixture ??= import(/* @vite-ignore */ modulePath).then(
            ({ createBuddyFixtureBus }) =>
              createBuddyFixtureBus(previewProjectId),
          );
          return (await fixture)(path, init) ?? nativeFetch(input, init);
        }
        return nativeFetch(input, init);
      };
    },
    { bodies, previewProjectId },
  );
}

export async function publishBuddyFixtureWorkChange(
  page: Page,
  workId: string,
  changeSeq: number,
) {
  await page.evaluate(
    ({ workId, changeSeq }) => {
      const fixture = window.buddyFixtureBus;
      if (!fixture?.publish) throw new Error("Buddy showcase bus is not ready");
      fixture.bodies["buddy.operator"] = {
        ...fixture.bodies["buddy.operator"],
        change_seq: changeSeq,
        recent_changes: [{ work_id: workId, change_seq: changeSeq }],
      };
      fixture.publish("buddy.operator");
    },
    { workId, changeSeq },
  );
}

export function nativeBuddyBodies(
  project_root: string,
  engine_identity: string,
) {
  const common = { project_root, coverage: "loaded_native_sessions" };
  return {
    "buddy.work": {
      ...common,
      next_cursor: null,
      sessions: [],
    },
    "buddy.decisions": {
      ...common,
      questions: [],
      recent: [],
      truncated: false,
    },
    "buddy.approvals": {
      ...common,
      engine_identity,
      warnings: [],
      sessions: [],
      receipts: [],
      truncated: false,
    },
  };
}

export function createBuddyFixtureBus(
  project_id: string,
  defaults: Bodies = {},
) {
  const encoder = new TextEncoder();
  let nextConnection = 0;
  let connection:
    | {
        id: string;
        revision: number;
        nextSeq: number;
        interests: Map<string, TopicKey>;
        send: (frame: BusFrame) => void;
      }
    | undefined;

  return (path: string, init?: RequestInit): Response | undefined => {
    if (path === "/v1/event-bus" && (init?.method ?? "GET") === "GET") {
      const id = `buddy-fixture-${++nextConnection}`;
      let dispose: () => void;
      const stream = new ReadableStream<Uint8Array>({
        start(controller) {
          const send = (frame: BusFrame) =>
            controller.enqueue(
              encoder.encode(`data: ${JSON.stringify(frame)}\n\n`),
            );
          connection = {
            id,
            revision: 0,
            nextSeq: 0,
            interests: new Map(),
            send,
          };
          const heartbeat = window.setInterval(
            () => send({ v: 1, topic: "_bus", type: "heartbeat", payload: {} }),
            15000,
          );
          dispose = () => {
            window.clearInterval(heartbeat);
            if (connection?.id === id) connection = undefined;
            init?.signal?.removeEventListener("abort", close);
            if (window.buddyFixtureBus?.disconnect === close)
              delete window.buddyFixtureBus.disconnect;
          };
          const close = () => {
            dispose();
            controller.close();
          };
          init?.signal?.addEventListener("abort", close, { once: true });
          if (window.buddyFixtureBus) window.buddyFixtureBus.disconnect = close;
          send({
            v: 1,
            topic: "_bus",
            type: "hello",
            payload: {
              connection_id: id,
              identity: {
                kind: "worker",
                instance_id: "buddy-fixture",
                project_id,
              },
              heartbeat_interval_ms: 15000,
              heartbeat_deadline_ms: 45000,
            },
          });
        },
        cancel() {
          dispose();
        },
      });
      return new Response(stream, {
        headers: { "Content-Type": "text/event-stream" },
      });
    }
    if (path !== "/v1/event-bus/control" || init?.method !== "POST") return;
    const control = JSON.parse(String(init.body)) as ControlRequest;
    const session = connection;
    if (!session || control.connection_id !== session.id)
      return new Response(null, { status: 404 });
    window.buddyFixtureBus?.controls.push(control);
    const keys = new Map<string, TopicKey>();
    if (control.replace) {
      const next = new Map<string, TopicKey>();
      for (const { topic, scope, cursor } of control.replace) {
        const key = { topic, scope };
        const id = topicKeyId(key);
        next.set(id, key);
        if (!session.interests.has(id) && cursor?.epoch !== session.id)
          keys.set(id, key);
      }
      session.interests = next;
    }
    for (const key of control.reset ?? []) {
      const id = topicKeyId(key);
      if (session.interests.has(id)) keys.set(id, key);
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
    const bodies = { ...defaults, ...window.buddyFixtureBus?.bodies };
    for (const key of keys.values()) {
      const body = bodies[key.topic as BuddyTopic];
      if (!body) continue;
      const seq = ++session.nextSeq;
      session.send({
        ...key,
        v: 1,
        type: body.unavailable === true ? "unavailable" : "snapshot",
        epoch: session.id,
        seq: String(seq),
        subscription_revision: session.revision,
        payload:
          body.unavailable === true
            ? { code: "unavailable" }
            : {
                status: "ready",
                truncated: false,
                ...body,
                schema_version: 1,
                revision: seq,
              },
      });
    }
    return Response.json(ack);
  };
}
