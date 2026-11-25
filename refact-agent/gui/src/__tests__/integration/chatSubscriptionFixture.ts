import { randomUUID } from "node:crypto";
import { createServer, type ServerResponse } from "node:http";
import { setImmediate } from "node:timers/promises";
import type {
  ChatCommand,
  VersionedSendCommand,
} from "../../services/refact/chatCommands";
import type {
  BusFrame,
  ControlRequest,
} from "../../services/refact/eventBus/protocol";
import {
  busKey,
  chatSnapshot,
  chunkSnapshot,
  PROJECT,
  sseWire,
} from "../chatBusFixture";

type FixtureCommand =
  | ChatCommand
  | (VersionedSendCommand & { client_request_id: string });

const SETTINGS_REVISION = "0123456789abcdef0123456789abcdef.1";

export async function startChatSubscriptionFixture() {
  const streams = new Map<
    string,
    { res: ServerResponse; revision: number; chats: Set<string> }
  >();
  const watching = (chatId: string) =>
    [...streams.values()].filter((stream) => stream.chats.has(chatId));
  const requests: { chatId: string; command: FixtureCommand }[] = [];
  const subscriptions: ControlRequest[] = [];
  const connections: string[] = [];
  const sequences = new Map<string, number>();
  const params = new Map<string, Record<string, unknown>>();
  const tasks = new Set<Promise<void>>();
  const failures: unknown[] = [];

  const envelope = (chatId: string, event: Record<string, unknown>) =>
    ({
      chat_id: chatId,
      seq: String(
        sequences.set(chatId, (sequences.get(chatId) ?? 0) + 1).get(chatId),
      ),
      ...event,
    }) as Record<string, unknown>;
  const makeFrame = (
    chatId: string,
    value: ReturnType<typeof envelope>,
    revision: number,
  ): BusFrame => ({
    v: 1,
    ...busKey(chatId),
    epoch: "fixture-cut",
    seq: String(sequences.get(chatId)),
    subscription_revision: revision,
    type: value.type === "snapshot" ? "snapshot" : "delta",
    payload: value,
  });
  const emit = (chatId: string, event: Record<string, unknown>) => {
    const value = envelope(chatId, event);
    for (const { res, revision } of watching(chatId))
      res.write(sseWire(makeFrame(chatId, value, revision)));
    return value;
  };
  const snapshot = (chatId: string) => {
    const base = chatSnapshot(chatId);
    return {
      ...base,
      thread: { ...base.thread, ...params.get(chatId) },
      settings_revision: SETTINGS_REVISION,
    };
  };

  const server = createServer((req, res) => {
    const task = (async () => {
      res.setHeader("Access-Control-Allow-Origin", "*");
      res.setHeader("Access-Control-Allow-Methods", "GET, POST, OPTIONS");
      res.setHeader(
        "Access-Control-Allow-Headers",
        "Content-Type, Authorization",
      );
      if (req.method === "OPTIONS") {
        res.writeHead(204).end();
        return;
      }
      const url = new URL(req.url ?? "/", "http://127.0.0.1");
      if (req.method === "GET" && url.pathname === "/v1/event-bus") {
        const id = randomUUID();
        connections.push(id);
        res.writeHead(200, {
          "Content-Type": "text/event-stream",
          "Cache-Control": "no-cache",
        });
        streams.set(id, { res, revision: 0, chats: new Set() });
        res.on("close", () => streams.delete(id));
        res.write(
          sseWire({
            v: 1,
            topic: "_bus",
            type: "hello",
            payload: {
              connection_id: id,
              identity: {
                kind: "worker",
                instance_id: "fixture-worker",
                project_id: PROJECT,
              },
              heartbeat_interval_ms: 15000,
              heartbeat_deadline_ms: 45000,
            },
          }),
        );
        return;
      }
      if (req.method === "POST" && url.pathname === "/v1/event-bus/control") {
        let body = "";
        for await (const chunk of req) body += String(chunk);
        const request = JSON.parse(body) as ControlRequest;
        const stream = streams.get(request.connection_id);
        if (!stream) {
          res.writeHead(404).end();
          return;
        }
        subscriptions.push(request);
        const added = new Set<string>();
        if (request.replace) {
          const next = new Set<string>();
          for (const { topic, scope, cursor } of request.replace) {
            if (
              topic !== "chat.thread" ||
              scope.kind !== "project" ||
              scope.project_id !== PROJECT ||
              !scope.chat_id
            ) {
              res.writeHead(400).end();
              return;
            }
            next.add(scope.chat_id);
            if (!cursor && !stream.chats.has(scope.chat_id))
              added.add(scope.chat_id);
          }
          stream.chats = next;
        }
        for (const { scope } of request.reset ?? []) {
          if (
            scope.kind === "project" &&
            scope.chat_id &&
            stream.chats.has(scope.chat_id)
          )
            added.add(scope.chat_id);
        }
        const ack = {
          request_id: request.request_id,
          subscription_revision: ++stream.revision,
        };
        stream.res.write(
          sseWire({
            v: 1,
            topic: "_bus",
            type: "subscription_ack",
            payload: ack,
          }),
        );
        for (const chatId of added) {
          const { seq: _unused, ...projection } = snapshot(chatId);
          const event = envelope(chatId, projection);
          stream.res.write(sseWire(makeFrame(chatId, event, stream.revision)));
        }
        res
          .writeHead(200, { "Content-Type": "application/json" })
          .end(JSON.stringify(ack));
        return;
      }
      const match = /^\/v1\/chats\/([^/]+)\/commands$/.exec(url.pathname);
      if (req.method !== "POST" || !match) {
        res.writeHead(404).end();
        return;
      }
      const chatId = decodeURIComponent(match[1]);
      let body = "";
      for await (const chunk of req) body += String(chunk);
      const command = JSON.parse(body) as FixtureCommand;
      requests.push({ chatId, command });
      if (chatId === "reject") {
        res.writeHead(409).end("fixture rejection");
        return;
      }
      const status = command.type === "set_params" ? "applied" : "queued";
      if (command.type === "set_params") {
        params.set(chatId, { ...params.get(chatId), ...command.patch });
        emit(chatId, { type: "thread_updated", ...command.patch });
      }
      emit(chatId, {
        type: "ack",
        client_request_id: command.client_request_id,
        accepted: true,
        result: { [status]: true },
      });
      if (command.type === "user_message_versioned") {
        emit(chatId, {
          type: "message_added",
          index: 0,
          message: {
            role: "user",
            message_id: "user-1",
            content: command.content,
          },
        });
        emit(chatId, { type: "stream_started", message_id: "assistant-1" });
      }
      if (command.type === "abort")
        emit(chatId, { type: "message_removed", message_id: "assistant-1" });
      res
        .writeHead(command.type === "user_message_versioned" ? 202 : 200, {
          "Content-Type": "application/json",
        })
        .end(
          JSON.stringify({
            status,
            client_request_id: command.client_request_id,
            settings_revision: SETTINGS_REVISION,
          }),
        );
    })().catch((error: unknown) => {
      failures.push(error);
      res.destroy();
    });
    tasks.add(task);
    void task.finally(() => tasks.delete(task));
  });
  await new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", resolve);
  });
  const address = server.address();
  if (!address || typeof address === "string")
    throw new Error("Missing fixture port");

  return {
    port: address.port,
    config: { host: "ide" as const, lspPort: address.port },
    requests,
    subscriptions,
    connections,
    failures,
    emit,
    snapshot,
    revision: SETTINGS_REVISION,
    active: (chatId: string) => watching(chatId).length,
    end: (chatId: string) => {
      for (const { res } of watching(chatId)) res.end();
    },
    emitChunked(chatId: string, payload: unknown, complete = true) {
      const seq = String((sequences.get(chatId) ?? 0) + 1);
      for (const { res, revision } of watching(chatId)) {
        const frames = chunkSnapshot(
          payload,
          {
            ...busKey(chatId),
            epoch: "fixture-cut",
            seq,
            subscription_revision: revision,
          },
          192,
        );
        for (const frame of complete ? frames : frames.slice(0, -1))
          res.write(sseWire(frame));
      }
      if (complete) sequences.set(chatId, Number(seq));
    },
    async fragmented(chatId: string, event: Record<string, unknown>) {
      const value = envelope(chatId, event);
      for (const { res, revision } of watching(chatId)) {
        const wire =
          ": heartbeat\r\n\r\n" +
          sseWire(makeFrame(chatId, value, revision)).replace(/\n/g, "\r\n");
        for (const byte of Buffer.from(wire)) {
          res.write(Buffer.from([byte]));
          await setImmediate();
        }
      }
    },
    async close() {
      for (const { res } of streams.values()) res.destroy();
      server.closeAllConnections();
      await new Promise<void>((resolve, reject) =>
        server.close((error) => (error ? reject(error) : resolve())),
      );
      await Promise.all(tasks);
      streams.clear();
    },
  };
}
