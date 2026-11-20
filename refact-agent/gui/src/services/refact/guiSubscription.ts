import type { EngineApiConfig } from "./apiUrl";

export type GuiSource =
  | { source: "sidebar" }
  | { source: "apps"; chat_id?: string }
  | { source: "chats"; chat_ids: string[] };

type Start = (
  fetchResponse: (signal: AbortSignal) => Promise<Response>,
) => () => void;

export class GuiSubscriptionError extends Error {
  constructor(
    readonly status: number,
    message = `SSE connection failed: ${status}`,
  ) {
    super(message);
  }
}
type Entry = { source: GuiSource; start: Start; stop?: () => void };
type Channel = {
  entry: Entry;
  opened: boolean;
  open: (response: Response) => void;
  reject: (error: Error) => void;
  stream: ReadableStream<Uint8Array>;
  sink: ReadableStreamDefaultController<Uint8Array>;
  stopped: boolean;
};

export function usesGuiSubscription(config: EngineApiConfig): boolean {
  return (
    config.host === "web" &&
    config.engineServed === true &&
    document.querySelector('meta[name="refact-gui-subscribe"][content="1"]') !==
      null
  );
}

const HEADER = 10;
const MAX_DATA = 64 * 1024;
const MAX_QUEUED_BYTES = 2 * 1024 * 1024;

async function readFrames(
  body: ReadableStream<Uint8Array>,
  frame: (
    slot: number,
    kind: number,
    generation: number,
    payload: Uint8Array,
  ) => void,
) {
  const reader = body.getReader();
  const header = new Uint8Array(HEADER);
  const view = new DataView(header.buffer);
  let filled = 0;
  let payload: Uint8Array | undefined;
  let used = 0;
  try {
    for (;;) {
      const chunk = await reader.read();
      if (chunk.done) break;
      let i = 0;
      while (i < chunk.value.length) {
        if (!payload) {
          const n = Math.min(HEADER - filled, chunk.value.length - i);
          header.set(chunk.value.subarray(i, i + n), filled);
          filled += n;
          i += n;
          if (filled !== HEADER) continue;
          const length = view.getUint32(6);
          const kind = header[1];
          if (kind > 2 || (kind !== 1 && length !== 2) || length > MAX_DATA)
            throw new Error("Invalid GUI subscription frame");
          payload = new Uint8Array(length);
        }
        const n = Math.min(payload.length - used, chunk.value.length - i);
        payload.set(chunk.value.subarray(i, i + n), used);
        i += n;
        used += n;
        if (used === payload.length) {
          frame(header[0], header[1], view.getUint32(2), payload);
          payload = undefined;
          used = filled = 0;
        }
      }
    }
    if (filled !== 0) throw new Error("Truncated GUI subscription frame");
  } finally {
    await reader.cancel().catch(() => undefined);
    reader.releaseLock();
  }
}

function fail(channel: Channel, error: Error) {
  channel.reject(error);
  channel.sink.error(error);
}

class PageSubscription {
  entries = new Set<Entry>();
  private controller?: AbortController;
  private scheduled = false;
  private generation = 0;

  constructor(private token: string | null) {}

  accepts(source: GuiSource) {
    const sources = [...this.entries].map((entry) => entry.source);
    if (source.source === "apps") {
      const encoder = new TextEncoder();
      return (
        encoder.encode(source.chat_id ?? "").length <= 128 &&
        sources.filter((s) => s.source === "apps").length < 62
      );
    }
    if (
      source.source === "chats" &&
      (!source.chat_ids.length ||
        source.chat_ids.length > 128 ||
        source.chat_ids.some((id) => !/^[A-Za-z0-9_-]{1,128}$/.test(id)))
    )
      return false;
    return !sources.some((s) => s.source === source.source);
  }

  change() {
    this.controller?.abort();
    this.controller = undefined;
    for (const entry of this.entries) {
      entry.stop?.();
      entry.stop = undefined;
    }
    if (this.entries.size === 0 || this.scheduled) return;
    this.scheduled = true;
    queueMicrotask(() => {
      this.scheduled = false;
      if (this.entries.size) void this.connect();
    });
  }

  private async connect() {
    const controller = new AbortController();
    const { signal } = controller;
    this.controller = controller;
    const generation = ++this.generation;
    const channels = new Map<number, Channel>();
    const slots = [...this.entries].map((entry, slot) => {
      let sink!: Channel["sink"];
      const stream = new ReadableStream<Uint8Array>(
        {
          start(value) {
            sink = value;
          },
          cancel() {
            const channel = channels.get(slot);
            if (channel) channel.stopped = true;
          },
        },
        { highWaterMark: MAX_QUEUED_BYTES, size: (bytes) => bytes.byteLength },
      );
      entry.stop = entry.start(
        (local) =>
          new Promise<Response>((open, reject) => {
            const channel = {
              entry,
              opened: false,
              open,
              reject,
              stream,
              sink,
              stopped: false,
            };
            channels.set(slot, channel);
            const stop = () => {
              channel.stopped = true;
              fail(
                channel,
                new DOMException("Subscription closed", "AbortError"),
              );
            };
            if (local.aborted) stop();
            else local.addEventListener("abort", stop, { once: true });
          }),
      );
      return { ...entry.source, slot, generation };
    });
    try {
      const response = await fetch("/v1/gui/subscribe", {
        method: "POST",
        mode: "same-origin",
        redirect: "error",
        signal,
        headers: {
          "Content-Type": "application/json",
          Accept: "application/octet-stream",
          ...(this.token && { Authorization: `Bearer ${this.token}` }),
        },
        body: JSON.stringify({ slots }),
      });
      if (!response.ok) throw new GuiSubscriptionError(response.status);
      if (
        !response.body ||
        response.headers.get("Content-Type")?.split(";")[0] !==
          "application/octet-stream"
      )
        throw new Error("Invalid GUI subscription response");
      await readFrames(response.body, (slot, kind, frameGeneration, bytes) => {
        if (signal.aborted) return;
        const channel = channels.get(slot);
        if (!channel || frameGeneration !== generation)
          throw new Error("Unknown GUI subscription slot");
        if (channel.stopped || !this.entries.has(channel.entry)) return;
        const status = (bytes[0] << 8) | bytes[1];
        if (kind === 0 && !channel.opened && status === 200) {
          channel.opened = true;
          channel.open(new Response(channel.stream));
        } else if (kind === 1 && channel.opened) {
          if ((channel.sink.desiredSize ?? 0) < bytes.length) {
            channel.stopped = true;
            fail(channel, new Error("GUI subscription slot backlog exceeded"));
          } else channel.sink.enqueue(bytes);
        } else if (kind === 2) {
          channels.delete(slot);
          if (status === 0 && channel.opened) channel.sink.close();
          else fail(channel, new GuiSubscriptionError(status));
        } else throw new Error("Unexpected GUI subscription frame");
      });
      if (channels.size)
        throw new Error("GUI subscription ended before slot close");
    } catch (error) {
      if (!signal.aborted)
        for (const channel of channels.values())
          fail(
            channel,
            error instanceof Error ? error : new Error(String(error)),
          );
    } finally {
      controller.abort();
      for (const channel of channels.values())
        fail(channel, new DOMException("Subscription closed", "AbortError"));
    }
  }
}

// Module state is private to this physical page. Never exchange session data or
// tokens with other pages. Changed credentials cannot reuse an old request.
const pages = new Map<string | null, PageSubscription>();

export function subscribeGuiSlot(
  token: string | null,
  source: GuiSource,
  start: Start,
): () => void {
  const page = pages.get(token) ?? new PageSubscription(token);
  if (!page.accepts(source)) {
    return start(() =>
      Promise.reject(
        new GuiSubscriptionError(
          400,
          "Invalid GUI subscription slot or slot limit exceeded",
        ),
      ),
    );
  }
  pages.set(token, page);
  const entry: Entry = { source, start };
  page.entries.add(entry);
  page.change();
  return () => {
    if (!page.entries.delete(entry)) return;
    entry.stop?.();
    page.change();
    if (!page.entries.size) pages.delete(token);
  };
}
