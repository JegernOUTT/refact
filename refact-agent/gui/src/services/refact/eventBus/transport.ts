import { getHostPostMessage } from "../../../hooks/usePostMessage";
import {
  BusProtocolError,
  MAX_RECORD_BYTES,
  encodeControl,
  encodeFrameAck,
  isAck,
  parseBusFrame,
  type Ack,
  type BusFrame,
  type ControlRequest,
  type FrameAck,
} from "./protocol";

export type BusTransport = {
  readonly connectWhileBrowserOffline?: boolean;
  watchAttachment?(changed: (retainPendingOpen: boolean) => void): () => void;
  open(signal: AbortSignal, onFrame: (frame: BusFrame) => void): Promise<void>;
  control(
    request: ControlRequest,
    signal: AbortSignal,
  ): Promise<Ack | undefined>;
  ack?(request: FrameAck, signal: AbortSignal): Promise<void>;
};

export class BusTransportError extends Error {
  constructor(
    readonly status: number,
    readonly phase: "open" | "control" | "ack",
  ) {
    super(`Event bus ${phase} failed (${status})`);
  }
}

export async function readBusSse(
  body: ReadableStream<Uint8Array>,
  onFrame: (frame: BusFrame) => void,
): Promise<void> {
  const reader = body.getReader();
  const decoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
  const buffer = new Uint8Array(MAX_RECORD_BYTES + 6);
  let size = 0;
  let dataBytes = 0;
  let data: string[] = [];
  let event = "";
  let skipLf = false;
  let firstLine = true;
  const line = () => {
    const offset =
      firstLine &&
      size >= 3 &&
      buffer[0] === 0xef &&
      buffer[1] === 0xbb &&
      buffer[2] === 0xbf
        ? 3
        : 0;
    firstLine = false;
    if (size === offset) {
      size = 0;
      if (data.length > 0) {
        if (event && event !== "message")
          throw new BusProtocolError("Unexpected SSE event type");
        let parsed: unknown;
        try {
          parsed = JSON.parse(data.join("\n"));
        } catch {
          throw new BusProtocolError("Invalid bus JSON");
        }
        onFrame(parseBusFrame(parsed));
      }
      data = [];
      dataBytes = 0;
      event = "";
      return;
    }
    const bytes = size - offset;
    const raw = decoder.decode(buffer.subarray(offset, size));
    size = 0;
    if (raw.startsWith(":")) return;
    const colon = raw.indexOf(":");
    const field = colon === -1 ? raw : raw.slice(0, colon);
    const valueStart = colon + (raw[colon + 1] === " " ? 2 : 1);
    const value = colon === -1 ? "" : raw.slice(valueStart);
    if (field === "event") event = value;
    if (field === "data") {
      dataBytes +=
        (colon === -1 ? 0 : bytes - valueStart) + Number(data.length > 0);
      if (dataBytes > MAX_RECORD_BYTES)
        throw new BusProtocolError("Event bus record exceeds limit");
      data.push(value);
    }
  };
  try {
    for (;;) {
      const chunk = await reader.read();
      if (chunk.done) return;
      let start = 0;
      const append = (end: number) => {
        const n = end - start;
        if (size + n > buffer.length)
          throw new BusProtocolError("Event bus line exceeds limit");
        buffer.set(chunk.value.subarray(start, end), size);
        size += n;
      };
      for (let i = 0; i < chunk.value.length; i++) {
        const byte = chunk.value[i];
        if (skipLf) {
          skipLf = false;
          if (byte === 10) {
            start = i + 1;
            continue;
          }
        }
        if (byte === 10 || byte === 13) {
          append(i);
          line();
          skipLf = byte === 13;
          start = i + 1;
        }
      }
      append(chunk.value.length);
    }
  } finally {
    void reader.cancel().catch(() => undefined);
    reader.releaseLock();
  }
}

export function fetchBusTransport(
  url: string,
  apiKey?: string | null,
  connectWhileBrowserOffline = false,
): BusTransport {
  const auth = apiKey ? { Authorization: `Bearer ${apiKey}` } : undefined;
  const init = {
    credentials: "same-origin",
    cache: "no-store",
    redirect: "error",
  } as const;
  return {
    connectWhileBrowserOffline,
    async open(signal, onFrame) {
      const response = await fetch(url, {
        ...init,
        signal,
        headers: { ...auth, Accept: "text/event-stream" },
      });
      if (!response.ok) throw new BusTransportError(response.status, "open");
      if (
        !/^text\/event-stream(?:[;\s]|$)/i.test(
          response.headers.get("content-type") ?? "",
        ) ||
        !response.body
      )
        throw new BusProtocolError("Expected an event bus stream", true);
      return readBusSse(response.body, onFrame);
    },
    async control(request, signal) {
      const response = await fetch(`${url}/control`, {
        ...init,
        method: "POST",
        signal,
        headers: {
          ...auth,
          Accept: "application/json",
          "Content-Type": "application/json",
        },
        body: encodeControl(request),
      });
      if (!response.ok) throw new BusTransportError(response.status, "control");
      const result: unknown = await response.json();
      if (!isAck(result) || result.request_id !== request.request_id)
        throw new BusProtocolError("Invalid event bus acknowledgment");
      return result;
    },
    async ack(request, signal) {
      const response = await fetch(`${url}/ack`, {
        ...init,
        method: "POST",
        signal,
        headers: { ...auth, "Content-Type": "application/json" },
        body: encodeFrameAck(request),
      });
      void response.body?.cancel().catch(() => undefined);
      if (!response.ok) throw new BusTransportError(response.status, "ack");
    },
  };
}

function isWebviewParent(source: MessageEventSource | null): boolean {
  if (!source || source === window) return false;
  try {
    if (!("frames" in source)) return false;
    return Array.prototype.includes.call(source, window);
  } catch {
    return false;
  }
}

type IntellijBusChannel = {
  subscribe(receive: (message: unknown) => void): () => void;
  send(message: Record<string, unknown>): void;
};

declare global {
  interface Window {
    refactIntellijEventBusV1?: IntellijBusChannel;
  }
}

type NativeSession = {
  openId: number;
  sessionId: number;
  attachmentGeneration: number;
};
type NativeOpen = {
  openId: number;
  signal: AbortSignal;
  session?: NativeSession;
  connectionId?: string;
  finish(error?: unknown): void;
  onFrame(frame: BusFrame): void;
};

let nextOpenId = 0;
const isId = (value: unknown, min: number): value is number =>
  typeof value === "number" && Number.isSafeInteger(value) && value >= min;

export function ideBusTransport(): BusTransport {
  const vscode = Boolean(window.acquireVsCodeApi);
  const hostOrigin = window.location.origin;
  let hostSource: MessageEventSource | undefined;
  let current: NativeOpen | undefined;
  let generation: number | undefined;
  let unsubscribe: (() => void) | undefined;
  let changed: ((retainPendingOpen: boolean) => void) | undefined;

  function post(message: Record<string, unknown>) {
    if (vscode) getHostPostMessage()(message);
    else window.refactIntellijEventBusV1?.send(message);
  }

  function advance(attachmentGeneration: number, retainPendingOpen = false) {
    generation = attachmentGeneration;
    changed?.(retainPendingOpen);
  }

  function receive(data: unknown, source?: MessageEventSource) {
    if (!data || typeof data !== "object") return;
    const message = data as Record<string, unknown>;
    const { type, openId, sessionId, attachmentGeneration } = message;
    if (!isId(attachmentGeneration, 0)) return;
    if (generation !== undefined && attachmentGeneration < generation) return;
    if (type === "eventBus/attachment") {
      if (generation !== attachmentGeneration) {
        const retired = current;
        advance(attachmentGeneration);
        retired?.finish();
      }
      return;
    }
    const active = current;
    if (!active || openId !== active.openId || !isId(sessionId, 1)) return;
    if (type === "eventBus/opened") {
      if (active.session) return;
      if (source) hostSource = source;
      if (generation === undefined) generation = attachmentGeneration;
      else if (attachmentGeneration > generation) {
        advance(attachmentGeneration, true);
        if (active !== current) return;
      }
      active.session = {
        openId: active.openId,
        sessionId,
        attachmentGeneration,
      };
      return;
    }
    if (
      type !== "eventBus/frame" ||
      !active.session ||
      active.session.sessionId !== sessionId ||
      active.session.attachmentGeneration !== attachmentGeneration
    )
      return;
    try {
      const frame = parseBusFrame(message.payload);
      if (frame.topic === "_bus" && frame.type === "hello")
        active.connectionId = frame.payload.connection_id;
      active.onFrame(frame);
    } catch (error) {
      active.finish(error);
    }
  }

  function listen() {
    if (unsubscribe) return;
    if (vscode) {
      const onMessage = ({ data, source, origin }: MessageEvent<unknown>) => {
        if (
          !source ||
          origin !== hostOrigin ||
          (hostSource ? source !== hostSource : !isWebviewParent(source))
        )
          return;
        receive(data, source);
      };
      window.addEventListener("message", onMessage);
      unsubscribe = () => window.removeEventListener("message", onMessage);
    } else {
      unsubscribe = window.refactIntellijEventBusV1?.subscribe(receive);
    }
  }

  function unlistenIfIdle() {
    if (changed !== undefined || current !== undefined) return;
    unsubscribe?.();
    unsubscribe = undefined;
  }

  return {
    watchAttachment(listener) {
      changed = listener;
      listen();
      return () => {
        changed = undefined;
        unlistenIfIdle();
      };
    },
    open(signal, onFrame) {
      return new Promise<void>((resolve, reject) => {
        if (signal.aborted) {
          resolve();
          return;
        }
        current?.finish();
        const active: NativeOpen = {
          openId: ++nextOpenId,
          signal,
          onFrame,
          finish(error?: unknown) {
            if (current !== active) return;
            current = undefined;
            signal.removeEventListener("abort", abort);
            unlistenIfIdle();
            try {
              post(
                active.session
                  ? { type: "eventBus/dispose", ...active.session }
                  : { type: "eventBus/cancelOpen", openId: active.openId },
              );
            } catch (cleanupError) {
              error ??= cleanupError;
            }
            if (error !== undefined) reject(error);
            else resolve();
          },
        };
        const abort = () => active.finish();
        current = active;
        signal.addEventListener("abort", abort, { once: true });
        try {
          listen();
          post({ type: "eventBus/ready", openId: active.openId });
        } catch (error) {
          active.finish(error);
        }
      });
    },
    control({ connection_id: connectionId, ...payload }, signal) {
      if (
        !current?.session ||
        current.session.attachmentGeneration !== generation ||
        signal !== current.signal ||
        signal.aborted ||
        connectionId !== current.connectionId
      )
        return Promise.resolve(undefined);
      const session = current.session;
      return new Promise((resolve) => {
        post({
          type: "eventBus/control",
          ...session,
          connectionId,
          payload,
        });
        resolve(undefined);
      });
    },
  };
}
