import { buildApiUrl, type EngineApiConfig } from "./apiUrl";
import { prepareBrowserHeaders } from "./browser";

export const BROWSER_SHELL_EVENTS = "/v1/browser/project/events/subscribe";

export const SHELL_EVENTS_KEEPALIVE_TIMEOUT_MS = 30_000;
export const SHELL_EVENTS_BACKOFF_MIN_MS = 250;
export const SHELL_EVENTS_BACKOFF_MAX_MS = 5_000;
export const SHELL_EVENTS_BATCH_MS = 50;
const HEALTHY_STREAM_MS = 1_000;
const MAX_EVENT_CHARS = 16 * 1024 * 1024;

export type BrowserShellResume = {
  runtime_id: string;
  epoch: number;
  seq: number;
};

export type ShellSecurityLevel =
  | "secure"
  | "neutral"
  | "warning"
  | "insecure"
  | "unknown";

export type ShellSecurity = {
  level: ShellSecurityLevel;
  cert_checks: "on" | "ignored";
  mixed_content: boolean;
  source: "visible_state" | "response" | "none";
};

export type ShellOwner = {
  name: string | null;
  opened_by_chat: string | null;
  last_chat: string | null;
};

export type ShellAgentStep = { index: number; action: string; summary: string };

export type ShellTabAgent = {
  chat_id: string;
  root_chat_id: string | null;
  batch_id: string;
  since_ms: number;
  step: ShellAgentStep | null;
};

export type ShellDialog = {
  dialog_id: string;
  kind: "alert" | "confirm" | "prompt" | "beforeunload";
  message: string;
  default_prompt: string;
  frame_origin: string;
  during_agent: boolean;
  opened_ms: number;
};

export type ShellChooser = {
  chooser_id: string;
  mode: "single" | "multiple";
  accept: string[];
  directory: boolean;
  frame_origin: string;
  opened_ms: number;
};

export type ShellAuthChallenge = {
  auth_id: string;
  origin: string;
  realm: string;
  scheme: string;
  is_proxy: boolean;
  retry: boolean;
  insecure: boolean;
  opened_ms: number;
};

export type ShellTabFields = {
  url: string;
  title: string;
  favicon_rev: number | null;
  loading: boolean;
  progress: number;
  can_go_back: boolean;
  can_go_forward: boolean;
  security: ShellSecurity;
  crashed: boolean;
  opener_tab_id: string | null;
  initiator: "user" | "agent" | "page" | "unknown";
  owner: ShellOwner;
  agent_access: "shared" | "user_only";
  zoom: number;
  agent: ShellTabAgent | null;
};

export type ShellTabState = ShellTabFields & {
  tab_id: string;
  dialog: ShellDialog | null;
  chooser: ShellChooser | null;
  auth: ShellAuthChallenge | null;
};

export type ShellTabPatch = Partial<ShellTabFields>;

export type ShellDownload = {
  download_id: string;
  tab_id: string | null;
  url: string;
  origin: string;
  filename: string;
  mime: string | null;
  total_bytes: number | null;
  received_bytes: number;
  state: "in_progress" | "completed" | "canceled" | "interrupted";
  actor: "user" | "agent";
  started_ms: number;
  finished_ms: number | null;
  error: string | null;
  available: boolean;
};

export type ShellAgentPhase = "start" | "step" | "tab" | "end";

export type ShellEvent =
  | { type: "snapshot"; tabs: ShellTabState[]; downloads: ShellDownload[] }
  | {
      type: "tab_created";
      tab: ShellTabState;
      opener_tab_id: string | null;
      disposition: "foreground" | "background" | "popup";
      initiator: "user" | "agent" | "page";
    }
  | { type: "tab_updated"; tab_id: string; patch: ShellTabPatch }
  | {
      type: "tab_closed";
      tab_id: string;
      reason: "user" | "agent" | "page" | "crashed" | "unknown";
    }
  | {
      type: "agent_activity";
      tab_id: string;
      chat_id: string;
      root_chat_id: string | null;
      batch_id: string;
      phase: ShellAgentPhase;
      step?: ShellAgentStep;
      ok?: boolean;
    }
  | { type: "dialog_opened"; tab_id: string; dialog: ShellDialog }
  | {
      type: "dialog_closed";
      tab_id: string;
      dialog_id: string;
      by: "user" | "agent" | "page" | "navigation" | "timeout" | "auto";
    }
  | { type: "file_chooser_opened"; tab_id: string; chooser: ShellChooser }
  | {
      type: "file_chooser_closed";
      tab_id: string;
      chooser_id: string;
      by: "user" | "agent" | "navigation" | "cancel";
    }
  | { type: "auth_required"; tab_id: string; auth: ShellAuthChallenge }
  | {
      type: "auth_resolved";
      tab_id: string;
      auth_id: string;
      by: "user" | "cancel" | "timeout" | "navigation" | "agent";
    }
  | { type: "download_updated"; download: ShellDownload }
  | { type: "download_removed"; download_id: string }
  | {
      type: "find_updated";
      tab_id: string;
      find_seq: number;
      matches: number;
      active: number;
      capped: boolean;
    }
  | { type: "runtime_changed"; new_runtime_id: string | null }
  | { type: "resync" }
  | { type: "unknown"; event_type: string };

export type ShellEnvelopeHeader = {
  v: 1;
  runtime_id: string | null;
  epoch: number;
  seq: number;
};

export type ShellEnvelope = ShellEnvelopeHeader & ShellEvent;

type Reader<T> = (value: unknown) => T | undefined;
type Schema<T> = { [K in keyof T]-?: Reader<T[K]> };

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === "object" && value !== null && !Array.isArray(value);

const string: Reader<string> = (value) =>
  typeof value === "string" ? value : undefined;
const id: Reader<string> = (value) =>
  typeof value === "string" && value.length > 0 ? value : undefined;
const boolean: Reader<boolean> = (value) =>
  typeof value === "boolean" ? value : undefined;
const count: Reader<number> = (value) =>
  typeof value === "number" && Number.isSafeInteger(value) && value >= 0
    ? value
    : undefined;
const unit: Reader<number> = (value) =>
  typeof value === "number" && value >= 0 && value <= 1 ? value : undefined;
const positive: Reader<number> = (value) =>
  typeof value === "number" && Number.isFinite(value) && value > 0
    ? value
    : undefined;

function nullable<T>(read: Reader<T>): Reader<T | null> {
  return (value) => (value === null ? null : read(value));
}

function oneOf<T extends string>(...values: T[]): Reader<T> {
  return (value) => values.find((candidate) => candidate === value);
}

function list<T>(read: Reader<T>): Reader<T[]> {
  return (value) => {
    if (!Array.isArray(value)) return undefined;
    const items: T[] = [];
    for (const item of value) {
      const parsed = read(item);
      if (parsed === undefined) return undefined;
      items.push(parsed);
    }
    return items;
  };
}

function readField<T, K extends keyof T>(
  out: Partial<T>,
  key: K,
  read: Reader<T[K]>,
  value: unknown,
): boolean {
  const parsed = read(value);
  if (parsed === undefined) return false;
  out[key] = parsed;
  return true;
}

function partial<T>(schema: Schema<T>): Reader<Partial<T>> {
  const keys = Object.keys(schema) as (keyof T & string)[];
  return (value) => {
    if (!isRecord(value)) return undefined;
    const out: Partial<T> = {};
    for (const key of keys)
      if (key in value && !readField(out, key, schema[key], value[key]))
        return undefined;
    return out;
  };
}

function strict<T>(schema: Schema<T>): Reader<T> {
  const keys = Object.keys(schema);
  const read = partial(schema);
  return (value) => {
    const out = read(value);
    if (!out || keys.some((key) => !(key in out))) return undefined;
    return out as T;
  };
}

const readSecurity = strict<ShellSecurity>({
  level: oneOf("secure", "neutral", "warning", "insecure", "unknown"),
  cert_checks: oneOf("on", "ignored"),
  mixed_content: boolean,
  source: oneOf("visible_state", "response", "none"),
});

const readStep = strict<ShellAgentStep>({
  index: count,
  action: string,
  summary: string,
});

const readAgent = strict<ShellTabAgent>({
  chat_id: id,
  root_chat_id: nullable(string),
  batch_id: id,
  since_ms: count,
  step: nullable(readStep),
});

const readDialog = strict<ShellDialog>({
  dialog_id: id,
  kind: oneOf("alert", "confirm", "prompt", "beforeunload"),
  message: string,
  default_prompt: string,
  frame_origin: string,
  during_agent: boolean,
  opened_ms: count,
});

const readChooser = strict<ShellChooser>({
  chooser_id: id,
  mode: oneOf("single", "multiple"),
  accept: list(string),
  directory: boolean,
  frame_origin: string,
  opened_ms: count,
});

const readAuth = strict<ShellAuthChallenge>({
  auth_id: id,
  origin: string,
  realm: string,
  scheme: string,
  is_proxy: boolean,
  retry: boolean,
  insecure: boolean,
  opened_ms: count,
});

const TAB_FIELDS: Schema<ShellTabFields> = {
  url: string,
  title: string,
  favicon_rev: nullable(count),
  loading: boolean,
  progress: unit,
  can_go_back: boolean,
  can_go_forward: boolean,
  security: readSecurity,
  crashed: boolean,
  opener_tab_id: nullable(string),
  initiator: oneOf("user", "agent", "page", "unknown"),
  owner: strict<ShellOwner>({
    name: nullable(string),
    opened_by_chat: nullable(string),
    last_chat: nullable(string),
  }),
  agent_access: oneOf("shared", "user_only"),
  zoom: positive,
  agent: nullable(readAgent),
};

const readTab = strict<ShellTabState>({
  tab_id: id,
  ...TAB_FIELDS,
  dialog: nullable(readDialog),
  chooser: nullable(readChooser),
  auth: nullable(readAuth),
});

const readPatch = partial(TAB_FIELDS);

const readDownload = strict<ShellDownload>({
  download_id: id,
  tab_id: nullable(id),
  url: string,
  origin: string,
  filename: string,
  mime: nullable(string),
  total_bytes: nullable(count),
  received_bytes: count,
  state: oneOf("in_progress", "completed", "canceled", "interrupted"),
  actor: oneOf("user", "agent"),
  started_ms: count,
  finished_ms: nullable(count),
  error: nullable(string),
  available: boolean,
});

type EventOf<T extends ShellEvent["type"]> = Omit<
  Extract<ShellEvent, { type: T }>,
  "type"
>;

const EVENT_READERS: {
  [T in Exclude<ShellEvent["type"], "unknown">]: Reader<EventOf<T>>;
} = {
  snapshot: strict<EventOf<"snapshot">>({
    tabs: list(readTab),
    downloads: list(readDownload),
  }),
  tab_created: strict<EventOf<"tab_created">>({
    tab: readTab,
    opener_tab_id: nullable(string),
    disposition: oneOf("foreground", "background", "popup"),
    initiator: oneOf("user", "agent", "page"),
  }),
  tab_updated: strict<EventOf<"tab_updated">>({
    tab_id: id,
    patch: readPatch,
  }),
  tab_closed: strict<EventOf<"tab_closed">>({
    tab_id: id,
    reason: oneOf("user", "agent", "page", "crashed", "unknown"),
  }),
  agent_activity: (value) => {
    const base = strict<Omit<EventOf<"agent_activity">, "step" | "ok">>({
      tab_id: id,
      chat_id: id,
      root_chat_id: nullable(string),
      batch_id: id,
      phase: oneOf("start", "step", "tab", "end"),
    })(value);
    const extra = partial<Pick<EventOf<"agent_activity">, "step" | "ok">>({
      step: readStep,
      ok: boolean,
    })(value);
    return base && extra ? { ...base, ...extra } : undefined;
  },
  dialog_opened: strict<EventOf<"dialog_opened">>({
    tab_id: id,
    dialog: readDialog,
  }),
  dialog_closed: strict<EventOf<"dialog_closed">>({
    tab_id: id,
    dialog_id: id,
    by: oneOf("user", "agent", "page", "navigation", "timeout", "auto"),
  }),
  file_chooser_opened: strict<EventOf<"file_chooser_opened">>({
    tab_id: id,
    chooser: readChooser,
  }),
  file_chooser_closed: strict<EventOf<"file_chooser_closed">>({
    tab_id: id,
    chooser_id: id,
    by: oneOf("user", "agent", "navigation", "cancel"),
  }),
  auth_required: strict<EventOf<"auth_required">>({
    tab_id: id,
    auth: readAuth,
  }),
  auth_resolved: strict<EventOf<"auth_resolved">>({
    tab_id: id,
    auth_id: id,
    by: oneOf("user", "cancel", "timeout", "navigation", "agent"),
  }),
  download_updated: strict<EventOf<"download_updated">>({
    download: readDownload,
  }),
  download_removed: strict<EventOf<"download_removed">>({
    download_id: id,
  }),
  find_updated: strict<EventOf<"find_updated">>({
    tab_id: id,
    find_seq: count,
    matches: count,
    active: count,
    capped: boolean,
  }),
  runtime_changed: strict<EventOf<"runtime_changed">>({
    new_runtime_id: nullable(id),
  }),
  resync: (value) => (isRecord(value) ? {} : undefined),
};

const isKnownEvent = (type: string): type is keyof typeof EVENT_READERS =>
  Object.prototype.hasOwnProperty.call(EVENT_READERS, type);

export function parseShellEnvelope(value: unknown): ShellEnvelope | null {
  if (!isRecord(value) || value.v !== 1) return null;
  const runtimeId = nullable(id)(value.runtime_id);
  const epoch = count(value.epoch);
  const seq = count(value.seq);
  const type = id(value.type);
  if (
    runtimeId === undefined ||
    epoch === undefined ||
    seq === undefined ||
    type === undefined
  )
    return null;
  const header: ShellEnvelopeHeader = {
    v: 1,
    runtime_id: runtimeId,
    epoch,
    seq,
  };
  if (!isKnownEvent(type))
    return { ...header, type: "unknown", event_type: type };
  const payload: unknown = EVENT_READERS[type](value);
  if (payload === undefined) return null;
  return { ...header, ...(payload as object), type } as ShellEnvelope;
}

export type ShellChannelClosed = {
  error?: string;
  resync?: boolean;
  permanent?: boolean;
};

export type ShellChannelOpen = { snapshotRequired: boolean };

export type BrowserShellEventsHandlers = {
  resume: () => BrowserShellResume | undefined;
  needsResync: () => boolean;
  onConnecting: () => void;
  onOpen: (detail: ShellChannelOpen) => void;
  onEvents: (events: ShellEnvelope[]) => void;
  onClosed: (detail: ShellChannelClosed) => void;
};

const PERMANENT_STATUSES = new Set([403, 422, 429]);

const isPermanent = (error: unknown) =>
  error instanceof BrowserShellEventsError &&
  error.status !== undefined &&
  PERMANENT_STATUSES.has(error.status);

export class BrowserShellEventsError extends Error {
  constructor(
    message: string,
    readonly status?: number,
    readonly code?: string,
  ) {
    super(message);
  }
}

class ShellProtocolError extends Error {}

function sseData(block: string): string | null {
  const data: string[] = [];
  for (const line of block.split("\n")) {
    const colon = line.indexOf(":");
    if (colon === 0) continue;
    if ((colon === -1 ? line : line.slice(0, colon)) !== "data") continue;
    const value = colon === -1 ? "" : line.slice(colon + 1);
    data.push(value.startsWith(" ") ? value.slice(1) : value);
  }
  return data.length > 0 ? data.join("\n") : null;
}

class SseDecoder {
  private decoder = new TextDecoder();
  private buffer = "";
  private scanned = 0;
  private carriageReturn = false;

  push(chunk: Uint8Array): string[] {
    return this.take(this.decoder.decode(chunk, { stream: true }));
  }

  private take(decoded: string): string[] {
    let text = this.carriageReturn ? `\r${decoded}` : decoded;
    this.carriageReturn = text.endsWith("\r");
    if (this.carriageReturn) text = text.slice(0, -1);
    this.buffer += text.replace(/\r\n?/g, "\n");
    const events: string[] = [];
    let start = 0;
    let end = this.buffer.indexOf("\n\n", Math.max(0, this.scanned - 1));
    while (end !== -1) {
      const data = sseData(this.buffer.slice(start, end));
      if (data !== null) events.push(data);
      start = end + 2;
      end = this.buffer.indexOf("\n\n", start);
    }
    this.buffer = this.buffer.slice(start);
    this.scanned = this.buffer.length;
    if (this.buffer.length > MAX_EVENT_CHARS)
      throw new ShellProtocolError("A browser event exceeded the size limit");
    return events;
  }
}

const isTerminal = (envelope: ShellEnvelope) =>
  envelope.type === "runtime_changed" || envelope.type === "resync";

async function readShellStream(
  body: ReadableStream<Uint8Array>,
  signal: AbortSignal,
  onBytes: () => void,
  onEnvelope: (envelope: ShellEnvelope) => void,
): Promise<"terminal" | "eof"> {
  const reader = body.getReader();
  const decoder = new SseDecoder();
  const cancel = () => {
    reader.cancel().catch(() => undefined);
  };
  signal.addEventListener("abort", cancel);
  try {
    for (;;) {
      const chunk = await reader.read();
      signal.throwIfAborted();
      if (chunk.done) return "eof";
      onBytes();
      for (const data of decoder.push(chunk.value)) {
        let raw: unknown;
        try {
          raw = JSON.parse(data);
        } catch {
          throw new ShellProtocolError("A browser event is not valid JSON");
        }
        const envelope = parseShellEnvelope(raw);
        if (!envelope)
          throw new ShellProtocolError("A browser event is malformed");
        onEnvelope(envelope);
        if (isTerminal(envelope)) return "terminal";
      }
    }
  } finally {
    signal.removeEventListener("abort", cancel);
    cancel();
  }
}

async function subscriptionError(response: Response) {
  let detail = `Browser event subscription failed (${response.status})`;
  let code: string | undefined;
  try {
    const body: unknown = await response.json();
    if (isRecord(body)) {
      if (typeof body.detail === "string" && body.detail) detail = body.detail;
      if (typeof body.code === "string") code = body.code;
    }
  } catch {
    return new BrowserShellEventsError(detail, response.status);
  }
  return new BrowserShellEventsError(detail, response.status, code);
}

const errorMessage = (error: unknown) =>
  error instanceof Error && error.message
    ? error.message
    : "The browser event stream failed";

/**
 * Keeps one shell event subscription open on the standalone SSE endpoint
 * (contract §2, §9). Events are delivered
 * in batches (one per animation frame or 50 ms). Every reconnect resumes from
 * `handlers.resume()`: at once after a terminal event, with backoff after a
 * failure; refusals that cannot succeed (403, 422, 429) are not retried.
 */
export function subscribeBrowserShellEvents(
  config: EngineApiConfig,
  apiKey: string | null | undefined,
  handlers: BrowserShellEventsHandlers,
): () => void {
  const url = buildApiUrl(config, BROWSER_SHELL_EVENTS);
  let stopped = false;
  let halted = false;
  let failures = 0;
  let snapshotRequired = true;
  let retry: ReturnType<typeof setTimeout> | undefined;
  let release: (() => void) | undefined;
  let current: { resync: () => void } | undefined;
  let pending: ShellEnvelope[] = [];
  let flushTimer: ReturnType<typeof setTimeout> | undefined;
  let flushFrame: number | undefined;

  const deliver = () => {
    clearTimeout(flushTimer);
    flushTimer = undefined;
    if (flushFrame !== undefined) cancelAnimationFrame(flushFrame);
    flushFrame = undefined;
    if (pending.length === 0) return;
    const batch = pending;
    pending = [];
    handlers.onEvents(batch);
  };

  const flush = () => {
    deliver();
    if (current && handlers.needsResync()) current.resync();
  };

  const scheduleFlush = () => {
    if (flushTimer !== undefined) return;
    flushTimer = setTimeout(flush, SHELL_EVENTS_BATCH_MS);
    if (typeof requestAnimationFrame === "function")
      flushFrame = requestAnimationFrame(flush);
  };

  const backoff = () => {
    const delay = Math.min(
      SHELL_EVENTS_BACKOFF_MAX_MS,
      SHELL_EVENTS_BACKOFF_MIN_MS * 2 ** failures,
    );
    failures += 1;
    return delay;
  };

  const resume = () => {
    deliver();
    const point = handlers.resume();
    snapshotRequired = point === undefined;
    return point;
  };

  const openStream = (
    open: (signal: AbortSignal) => Promise<Response>,
  ): (() => void) => {
    const controller = new AbortController();
    let detached = false;
    let resyncing = false;
    let openedAt: number | undefined;
    let keepalive: ReturnType<typeof setTimeout> | undefined;
    const stream = {
      resync: () => {
        resyncing = true;
        controller.abort();
      },
    };
    const arm = () => {
      clearTimeout(keepalive);
      keepalive = setTimeout(() => {
        controller.abort(
          new BrowserShellEventsError("The browser event stream timed out"),
        );
      }, SHELL_EVENTS_KEEPALIVE_TIMEOUT_MS);
    };
    const run = async (): Promise<"terminal" | "eof"> => {
      const response = await open(controller.signal);
      controller.signal.throwIfAborted();
      if (!response.ok) throw await subscriptionError(response);
      if (!response.body)
        throw new BrowserShellEventsError("The browser event stream is empty");
      if (
        response.headers.get("Content-Type")?.split(";")[0].trim() !==
        "text/event-stream"
      )
        throw new BrowserShellEventsError(
          "The browser event stream has an unexpected type",
        );
      openedAt = Date.now();
      handlers.onOpen({ snapshotRequired });
      arm();
      return readShellStream(response.body, controller.signal, arm, (event) => {
        pending.push(event);
        if (!isTerminal(event)) scheduleFlush();
      });
    };
    const finish = (outcome: "terminal" | "eof" | "resync" | Error) => {
      clearTimeout(keepalive);
      if (current === stream) current = undefined;
      if (detached || stopped) return;
      deliver();
      if (outcome === "terminal" || outcome === "resync") {
        failures = 0;
        handlers.onClosed({});
        reconnect(0);
        return;
      }
      if (isPermanent(outcome)) {
        halted = true;
        handlers.onClosed({ error: errorMessage(outcome), permanent: true });
        return;
      }
      if (openedAt !== undefined && Date.now() - openedAt >= HEALTHY_STREAM_MS)
        failures = 0;
      handlers.onClosed(
        outcome === "eof"
          ? { error: "The browser event stream ended" }
          : {
              error: errorMessage(outcome),
              ...(outcome instanceof ShellProtocolError
                ? { resync: true }
                : {}),
            },
      );
      reconnect(backoff());
    };
    current = stream;
    handlers.onConnecting();
    arm();
    void run().then(finish, (error: unknown) => {
      const reason: unknown = controller.signal.reason;
      finish(
        resyncing
          ? "resync"
          : reason instanceof BrowserShellEventsError
            ? reason
            : error instanceof Error
              ? error
              : new BrowserShellEventsError(errorMessage(error)),
      );
    });
    return () => {
      detached = true;
      controller.abort();
    };
  };

  const connect = () => {
    retry = undefined;
    if (stopped || halted) return;
    release?.();
    release = openStream((signal) => {
      const point = resume();
      return fetch(url, {
        method: "POST",
        headers: prepareBrowserHeaders(
          new Headers({
            "Content-Type": "application/json",
            Accept: "text/event-stream",
          }),
          apiKey,
        ),
        body: JSON.stringify(point ? { resume: point } : {}),
        cache: "no-store",
        signal,
      });
    });
  };

  const reconnect = (delay: number) => {
    retry = setTimeout(connect, delay);
  };

  connect();
  return () => {
    if (stopped) return;
    stopped = true;
    clearTimeout(retry);
    release?.();
    deliver();
  };
}
