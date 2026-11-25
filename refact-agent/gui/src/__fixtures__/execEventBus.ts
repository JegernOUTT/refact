import { http, type HttpHandler } from "msw";
import type {
  ControlRequest,
  ErrorCode,
  TopicKey,
} from "../services/refact/eventBus/protocol";
import type {
  ExecListResponse,
  ExecProcessDelta,
  ExecProcessPayload,
  ExecProcessSnapshot,
} from "../services/refact/exec";

export function execRow(
  process_id: string,
  overrides: Partial<ExecProcessSnapshot> = {},
): ExecProcessSnapshot {
  return {
    process_id,
    status: "running",
    command_preview: "/bin/zsh",
    created_at_ms: 1,
    tty: true,
    service_name: null,
    ...overrides,
  };
}

export function execSnapshot(
  process: ExecProcessSnapshot,
  mode: "raw" | "transcript",
  output: Partial<ExecProcessPayload["output"]> = {},
  command = process.command_preview,
): ExecProcessPayload {
  return {
    process: { ...process, command },
    output: {
      mode,
      start: 0,
      next: 0,
      chunks: [],
      truncated: false,
      ...output,
    },
  };
}

type Initial = {
  type: "snapshot" | "delta" | "unavailable";
  payload:
    | ExecListResponse
    | ExecProcessPayload
    | ExecProcessDelta
    | { code: ErrorCode };
};
type InitialFrame = (key: TopicKey, reset: boolean) => Initial | undefined;

export function execEventBus(initial?: InitialFrame) {
  let stream: ReadableStreamDefaultController<Uint8Array> | undefined;
  let revision = 0;
  let desired = new Map<string, TopicKey>();
  const seq = new Map<string, number>();
  const opens: { url: string; authorization: string | null }[] = [];
  const controls: ControlRequest[] = [];
  const id = ({ topic, scope }: TopicKey) => JSON.stringify([topic, scope]);
  const encoder = new TextEncoder();
  const send = (frame: unknown) =>
    stream?.enqueue(encoder.encode(`data: ${JSON.stringify(frame)}\n\n`));
  const publish = (key: TopicKey, frame: Initial) => {
    const next = (seq.get(id(key)) ?? 0) + 1;
    seq.set(id(key), next);
    send({
      v: 1,
      ...key,
      epoch: "exec-fixture",
      seq: String(next),
      subscription_revision: revision,
      ...frame,
    });
  };
  const feed = (url: string, headers: Headers, signal?: AbortSignal | null) => {
    opens.push({ url, authorization: headers.get("Authorization") });
    revision = 0;
    seq.clear();
    desired.clear();
    return new Response(
      new ReadableStream<Uint8Array>({
        start(controller) {
          stream = controller;
          send({
            v: 1,
            topic: "_bus",
            type: "hello",
            payload: {
              connection_id: "00000000-0000-4000-8000-000000000099",
              identity: {
                kind: "worker",
                instance_id: "worker-exec-test",
                project_id: "project-fixture",
              },
              heartbeat_interval_ms: 15000,
              heartbeat_deadline_ms: 45000,
            },
          });
          signal?.addEventListener(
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
      }),
      { headers: { "Content-Type": "text/event-stream" } },
    );
  };
  const control = (request: ControlRequest) => {
    controls.push(request);
    const added: TopicKey[] = [];
    if (request.replace) {
      const next = new Map<string, TopicKey>();
      for (const { topic, scope } of request.replace) {
        const key = { topic, scope };
        next.set(id(key), key);
        if (!desired.has(id(key))) added.push(key);
      }
      desired = next;
    }
    const ack = {
      request_id: request.request_id,
      subscription_revision: ++revision,
    };
    send({ v: 1, topic: "_bus", type: "subscription_ack", payload: ack });
    const hydrate = (key: TopicKey, reset: boolean) => {
      const frame = initial?.(key, reset);
      if (frame) publish(key, frame);
    };
    added.forEach((key) => hydrate(key, false));
    request.reset?.forEach((key) => hydrate(key, true));
    return Response.json(ack);
  };
  const handlers: HttpHandler[] = [
    http.get("*/v1/event-bus", ({ request }) =>
      feed(request.url, request.headers, request.signal),
    ),
    http.post("*/v1/event-bus/control", async ({ request }) =>
      control((await request.json()) as ControlRequest),
    ),
  ];
  return {
    feed,
    control,
    handlers,
    opens,
    controls,
    keys: () => [...desired.values()],
    heartbeat: () =>
      send({ v: 1, topic: "_bus", type: "heartbeat", payload: {} }),
    publish,
    fail(key: TopicKey, code: ErrorCode) {
      send({
        v: 1,
        topic: "_bus",
        type: "topic_error",
        payload: { ...key, code },
      });
    },
    close() {
      const current = stream;
      stream = undefined;
      current?.close();
    },
  };
}

export function emptyExecList(key: TopicKey): Initial | undefined {
  if (key.topic === "exec.list")
    return { type: "snapshot", payload: { processes: [] } };
}
