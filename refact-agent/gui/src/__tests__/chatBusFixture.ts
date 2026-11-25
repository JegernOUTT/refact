import { vi } from "vitest";
import type { EventEnvelope } from "../services/refact/chatSubscription";
import type {
  BusFrame,
  ControlRequest,
  DataEnvelope,
  TopicKey,
  TopicError,
} from "../services/refact/eventBus/protocol";

export const PROJECT = "project-fixture";
export const busKey = (chat_id: string) =>
  ({
    topic: "chat.thread",
    scope: { kind: "project", project_id: PROJECT, chat_id },
  }) satisfies TopicKey;

export function chatSnapshot(
  chatId: string,
  seq = "0",
): Extract<EventEnvelope, { type: "snapshot" }> {
  return {
    type: "snapshot",
    chat_id: chatId,
    seq,
    thread: {
      id: chatId,
      title: "Restored chat",
      model: "fixture-model",
      mode: "agent",
      tool_use: "agent",
      context_tokens_cap: null,
      include_project_info: true,
      is_title_generated: false,
      auto_approve_editing_tools: false,
      auto_approve_dangerous_commands: false,
    },
    runtime: {
      state: "idle",
      paused: false,
      error: null,
      queue_size: 0,
      pause_reasons: [],
      queued_items: [],
    },
    messages: [],
    background_agents: [],
  };
}

export const sseWire = (frame: BusFrame) =>
  `data: ${JSON.stringify(frame)}\n\n`;

export function chunkSnapshot(
  payload: unknown,
  meta: TopicKey & {
    epoch: string;
    seq: string;
    subscription_revision: number;
  },
  size = 64 * 1024,
): DataEnvelope[] {
  const bytes = new TextEncoder().encode(JSON.stringify(payload));
  const count = Math.ceil(bytes.length / size);
  const frames: DataEnvelope[] = [
    {
      v: 1,
      ...meta,
      type: "snapshot_begin",
      payload: {
        encoding: "base64-json",
        byte_length: bytes.length,
        chunk_count: count,
      },
    },
  ];
  for (let offset = 0; offset < bytes.length; offset += size) {
    const part = bytes.subarray(offset, offset + size);
    let binary = "";
    for (let i = 0; i < part.length; i += 8192)
      binary += String.fromCharCode(...part.subarray(i, i + 8192));
    frames.push({
      v: 1,
      ...meta,
      type: "snapshot_chunk",
      payload: { index: Math.floor(offset / size), data: btoa(binary) },
    });
  }
  frames.push({
    v: 1,
    ...meta,
    type: "snapshot_end",
    payload: { chunk_count: count },
  });
  return frames;
}

export function mockChatBus() {
  const streams: {
    sink: ReadableStreamDefaultController<Uint8Array>;
    revision: number;
    signal?: AbortSignal | null;
  }[] = [];
  const controls: ControlRequest[] = [];
  const encoder = new TextEncoder();
  const rejections = new Map<
    string,
    { code: TopicError["code"]; release?: Promise<void> }
  >();
  const fetchMock = vi.fn<typeof fetch>((input, init) => {
    const url = String(input);
    if (url.endsWith("/v1/event-bus/control")) {
      const request = JSON.parse(String(init?.body)) as ControlRequest;
      const stream = streams.at(-1);
      if (!stream) throw new Error("Bus control before GET");
      controls.push(request);
      const rejection = (request.replace ?? request.reset)?.find(
        (key) =>
          key.scope.kind === "project" &&
          rejections.has(key.scope.chat_id ?? ""),
      );
      if (rejection?.scope.kind === "project") {
        const chatId = rejection.scope.chat_id ?? "";
        const rejectionReply = rejections.get(chatId);
        rejections.delete(chatId);
        if (rejectionReply) {
          const { code, release } = rejectionReply;
          return (release ?? Promise.resolve()).then(() => {
            stream.sink.enqueue(
              encoder.encode(
                sseWire({
                  v: 1,
                  topic: "_bus",
                  type: "topic_error",
                  payload: {
                    topic: rejection.topic,
                    scope: rejection.scope,
                    code,
                    request_id: request.request_id,
                  },
                }),
              ),
            );
            return new Response(null, {
              status: code === "not_found" ? 404 : 403,
            });
          });
        }
      }
      const ack = {
        request_id: request.request_id,
        subscription_revision: ++stream.revision,
      };
      stream.sink.enqueue(
        encoder.encode(
          sseWire({
            v: 1,
            topic: "_bus",
            type: "subscription_ack",
            payload: ack,
          }),
        ),
      );
      return Promise.resolve(new Response(JSON.stringify(ack)));
    }
    if (!url.endsWith("/v1/event-bus"))
      return Promise.resolve(new Response(null, { status: 404 }));
    const data = new ReadableStream<Uint8Array>({
      start(sink) {
        streams.push({ sink, revision: 0, signal: init?.signal });
        const id = streams.length.toString(16).padStart(12, "0");
        sink.enqueue(
          encoder.encode(
            sseWire({
              v: 1,
              topic: "_bus",
              type: "hello",
              payload: {
                connection_id: `00000000-0000-4000-8000-${id}`,
                identity: {
                  kind: "worker",
                  instance_id: "worker-fixture",
                  project_id: PROJECT,
                },
                heartbeat_interval_ms: 15000,
                heartbeat_deadline_ms: 45000,
              },
            }),
          ),
        );
        init?.signal?.addEventListener(
          "abort",
          () => {
            try {
              sink.close();
            } catch {
              /* already closed */
            }
          },
          { once: true },
        );
      },
    });
    return Promise.resolve(
      new Response(data, {
        headers: { "Content-Type": "text/event-stream" },
      }),
    );
  });
  vi.stubGlobal("fetch", fetchMock);
  const current = () => {
    const stream = streams.at(-1);
    if (!stream) throw new Error("Bus stream not open");
    return stream;
  };
  const meta = (chatId: string, seq: string, epoch = "epoch-a") => ({
    ...busKey(chatId),
    seq,
    epoch,
    subscription_revision: current().revision,
  });
  const wire = (text: string) => current().sink.enqueue(encoder.encode(text));
  const emit = (frame: BusFrame) => wire(sseWire(frame));
  const chat = (
    event: { chat_id: string; type: string },
    seq: string,
    epoch?: string,
  ) =>
    emit({
      v: 1,
      ...meta(event.chat_id, seq, epoch),
      type: event.type === "snapshot" ? "snapshot" : "delta",
      payload: event,
    });
  return {
    rejectAdmission: (
      chatId: string,
      code: TopicError["code"] = "not_found",
      release?: Promise<void>,
    ) => rejections.set(chatId, { code, release }),
    controls,
    streams,
    fetchMock,
    wire,
    emit,
    chat,
    meta,
    end: () => current().sink.close(),
  };
}
