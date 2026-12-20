import {
  buildApiUrl,
  type EngineApiConfig,
} from "../../services/refact/apiUrl";

/** Same shape as `VoiceConnection`: an engine endpoint plus its bearer key. */
export type AutomationConnection = EngineApiConfig & { apiKey?: string | null };

export const FEED_STATES = [
  "arming",
  "running",
  "paused",
  "ending",
  "ended",
] as const;
export type FeedState = (typeof FEED_STATES)[number];
export const FEED_CHAT_MODES = ["latest", "thread", "each", "off"] as const;
export type FeedChatMode = (typeof FEED_CHAT_MODES)[number];
export const FEED_MODEL_MODES = ["next", "off", "wake"] as const;
export type FeedModelMode = (typeof FEED_MODEL_MODES)[number];
export const FEED_ITEM_STATES = [
  "open",
  "complete",
  "partial",
  "failed",
  "cancelled",
] as const;
export type FeedItemState = (typeof FEED_ITEM_STATES)[number];

export type AutomationFeedPart = {
  id: string;
  state: string;
  /** `text`, `text/*`, `image/*` or `video/*`. */
  m_type?: string;
  /** Inline content: text, or base64 without a `data:` prefix for media. */
  m_content?: string;
  /** Opaque reference to bytes served by `fetchAutomationMedia`. */
  media_id?: string;
  reason?: string;
  [key: string]: unknown;
};

export type AutomationFeedItem = {
  seq: number;
  revision: number;
  kind: string;
  summary: string;
  source_index: number | null;
  data: unknown;
  state: string;
  parts: AutomationFeedPart[];
  repeats: number;
  observed_at_ms?: number;
  accepted_at_ms?: number;
  [key: string]: unknown;
};

export type AutomationFeed = {
  id: string;
  name: string;
  state: string;
  revision: number;
  chat: string;
  model: string;
  matched: number;
  emitted: number;
  dropped: number;
  archive_warning?: string;
  gapReason?: string;
  last_seq: number | null;
  /** Oldest first, at most the latest items the engine keeps for the UI. */
  items: AutomationFeedItem[];
  /** The tool call that registered this feed, when the engine reports it. */
  tool_call_id?: string;
  [key: string]: unknown;
};

export type AutomationProgress = {
  run_id?: string;
  label: string;
  done: number;
  /** `null` when the workflow does not know its total. */
  total: number | null;
  controls: Record<string, unknown>;
};

export type AutomationDesktop = {
  enabled: boolean;
  available: boolean;
  reason?: string;
};

export type AutomationSnapshot = {
  desktop: AutomationDesktop;
  feeds: AutomationFeed[];
  progress?: AutomationProgress;
};

export type AutomationOp =
  | "desktop_start"
  | "desktop_stop"
  | "pause"
  | "resume"
  | "stop"
  | "update"
  | "steer";

export class AutomationRequestError extends Error {
  constructor(
    public readonly status: number,
    message: string,
  ) {
    super(message);
    this.name = "AutomationRequestError";
  }
}

type Json = Record<string, unknown>;

const isRecord = (value: unknown): value is Json =>
  typeof value === "object" && value !== null && !Array.isArray(value);

const count = (value: unknown, fallback = 0): number =>
  typeof value === "number" && Number.isSafeInteger(value) && value >= 0
    ? value
    : fallback;

const text = (value: unknown, fallback = ""): string =>
  typeof value === "string" ? value : fallback;

const optionalText = (value: unknown): string | undefined =>
  typeof value === "string" && value.length > 0 ? value : undefined;

const optionalTime = (value: unknown): number | undefined =>
  typeof value === "number" && Number.isFinite(value) && value >= 0
    ? value
    : undefined;

export function parseFeedPart(value: unknown): AutomationFeedPart | null {
  if (!isRecord(value) || typeof value.id !== "string" || value.id === "")
    return null;
  const part: AutomationFeedPart = {
    ...value,
    id: value.id,
    state: text(value.state, "ready"),
  };
  for (const key of ["m_type", "m_content", "media_id", "reason"] as const) {
    if (typeof value[key] !== "string") Reflect.deleteProperty(part, key);
  }
  return part;
}

export function parseFeedItem(value: unknown): AutomationFeedItem | null {
  if (!isRecord(value)) return null;
  const seq = value.seq;
  if (typeof seq !== "number" || !Number.isSafeInteger(seq) || seq < 0)
    return null;
  const item: AutomationFeedItem = {
    ...value,
    seq,
    revision: count(value.revision),
    kind: text(value.kind),
    summary: text(value.summary),
    source_index:
      typeof value.source_index === "number" &&
      Number.isSafeInteger(value.source_index)
        ? value.source_index
        : null,
    data: value.data ?? null,
    state: text(value.state, "open"),
    parts: Array.isArray(value.parts)
      ? value.parts.flatMap((part: unknown) => {
          const parsed = parseFeedPart(part);
          return parsed ? [parsed] : [];
        })
      : [],
    repeats: count(value.repeats, 1),
  };
  const observed = optionalTime(value.observed_at_ms);
  const accepted = optionalTime(value.accepted_at_ms);
  if (observed === undefined) Reflect.deleteProperty(item, "observed_at_ms");
  else item.observed_at_ms = observed;
  if (accepted === undefined) Reflect.deleteProperty(item, "accepted_at_ms");
  else item.accepted_at_ms = accepted;
  return item;
}

function callerToolCallId(value: Json): string | undefined {
  const caller = value.caller;
  return (
    optionalText(value.tool_call_id) ??
    (isRecord(caller) ? optionalText(caller.tool_call_id) : undefined)
  );
}

export function parseFeed(value: unknown): AutomationFeed | null {
  if (!isRecord(value) || typeof value.id !== "string" || value.id === "")
    return null;
  // One logical item per sequence number: keep its newest revision.
  const bySeq = new Map<number, AutomationFeedItem>();
  if (Array.isArray(value.items)) {
    for (const raw of value.items) {
      const item = parseFeedItem(raw);
      if (!item) continue;
      const known = bySeq.get(item.seq);
      if (!known || item.revision >= known.revision) bySeq.set(item.seq, item);
    }
  }
  const lastSeq = value.last_seq;
  const feed: AutomationFeed = {
    ...value,
    id: value.id,
    name: text(value.name) || value.id,
    state: text(value.state, "running"),
    revision: count(value.revision),
    chat: text(value.chat, "thread"),
    model: text(value.model, "next"),
    matched: count(value.matched),
    emitted: count(value.emitted),
    dropped: count(value.dropped),
    archive_warning: optionalText(value.archive_warning),
    gapReason: isRecord(value.last_gap)
      ? optionalText(value.last_gap.reason)
      : undefined,
    last_seq:
      typeof lastSeq === "number" && Number.isSafeInteger(lastSeq)
        ? lastSeq
        : null,
    items: [...bySeq.values()].sort((a, b) => a.seq - b.seq),
  };
  const toolCallId = callerToolCallId(value);
  if (toolCallId) feed.tool_call_id = toolCallId;
  else Reflect.deleteProperty(feed, "tool_call_id");
  return feed;
}

export function parseProgress(value: unknown): AutomationProgress | undefined {
  if (!isRecord(value) || typeof value.label !== "string") return undefined;
  const done = value.done;
  if (typeof done !== "number" || !Number.isFinite(done) || done < 0)
    return undefined;
  const total = value.total;
  const progress: AutomationProgress = {
    label: value.label,
    done,
    total:
      typeof total === "number" && Number.isFinite(total) && total >= 0
        ? total
        : null,
    controls: isRecord(value.controls) ? { ...value.controls } : {},
  };
  const runId = optionalText(value.run_id);
  if (runId) progress.run_id = runId;
  return progress;
}

/** Validates an automation response, keeping unknown fields for newer engines. */
export function parseAutomation(value: unknown): AutomationSnapshot | null {
  if (!isRecord(value) || !isRecord(value.desktop)) return null;
  const { enabled, available, reason } = value.desktop;
  if (typeof enabled !== "boolean" || typeof available !== "boolean")
    return null;
  if (value.feeds !== undefined && !Array.isArray(value.feeds)) return null;
  const desktop: AutomationDesktop = { enabled, available };
  const why = optionalText(reason);
  if (why) desktop.reason = why;
  const seen = new Set<string>();
  const feeds = (Array.isArray(value.feeds) ? value.feeds : []).flatMap(
    (raw: unknown) => {
      const feed = parseFeed(raw);
      if (!feed || seen.has(feed.id)) return [];
      seen.add(feed.id);
      return [feed];
    },
  );
  const snapshot: AutomationSnapshot = { desktop, feeds };
  const progress = parseProgress(value.progress);
  if (progress) snapshot.progress = progress;
  return snapshot;
}

export function isTerminalFeedState(state: string): boolean {
  return state === "ended";
}

export function feedIsLive(feed: Pick<AutomationFeed, "state">): boolean {
  return !isTerminalFeedState(feed.state);
}

export function isTerminalItemState(state: string): boolean {
  return (
    state === "complete" ||
    state === "partial" ||
    state === "failed" ||
    state === "cancelled"
  );
}

export function automationPath(chatId: string): string {
  return `/v1/chats/${encodeURIComponent(chatId)}/automation`;
}

export type MediaKind = "image" | "video";

export function mediaKind(mime: string | undefined): MediaKind | null {
  if (mime?.startsWith("image/")) return "image";
  if (mime?.startsWith("video/")) return "video";
  return null;
}

const MAX_ERROR_CHARS = 240;

async function errorMessage(response: Response): Promise<string> {
  let detail: string | undefined;
  try {
    const body: unknown = await response.json();
    if (isRecord(body)) {
      detail =
        optionalText(body.detail) ??
        optionalText(body.error) ??
        optionalText(body.message);
    }
  } catch {
    /* Not every failure carries a JSON body. */
  }
  if (detail) {
    const trimmed = detail.trim();
    return trimmed.length > MAX_ERROR_CHARS
      ? `${trimmed.slice(0, MAX_ERROR_CHARS)}…`
      : trimmed;
  }
  if (response.status === 401 || response.status === 403)
    return "You don't have access to automation in this chat.";
  if (response.status === 404) return "This chat is not open on the engine.";
  return `Automation request failed (${response.status}).`;
}

async function request(
  connection: AutomationConnection,
  path: string,
  init: RequestInit,
): Promise<AutomationSnapshot> {
  const { apiKey, ...engine } = connection;
  const response = await fetch(buildApiUrl(engine, path), {
    ...init,
    credentials: "same-origin",
    redirect: "error",
    cache: "no-store",
    headers: {
      ...(init.body === undefined
        ? {}
        : { "Content-Type": "application/json" }),
      ...(apiKey ? { Authorization: `Bearer ${apiKey}` } : {}),
    },
  });
  if (!response.ok)
    throw new AutomationRequestError(
      response.status,
      await errorMessage(response),
    );
  let body: unknown;
  try {
    body = await response.json();
  } catch {
    body = undefined;
  }
  const snapshot = parseAutomation(body);
  if (!snapshot)
    throw new AutomationRequestError(
      response.status,
      "The engine returned an invalid automation status.",
    );
  return snapshot;
}

export function fetchAutomation(
  connection: AutomationConnection,
  chatId: string,
  signal?: AbortSignal,
): Promise<AutomationSnapshot> {
  return request(connection, automationPath(chatId), {
    method: "GET",
    signal,
  });
}

export function postAutomation(
  connection: AutomationConnection,
  chatId: string,
  op: AutomationOp,
  args: Record<string, unknown> = {},
  signal?: AbortSignal,
): Promise<AutomationSnapshot> {
  return request(connection, automationPath(chatId), {
    method: "POST",
    signal,
    body: JSON.stringify({ op, args }),
  });
}

/** Engine-wide automation status: names no chat. */
export const AUTOMATION_STATUS_PATH = "/v1/automation/status";

/**
 * Whether this engine can run a desktop at all, for a draft that has no engine
 * chat yet. Carries no chat or draft id and changes nothing.
 */
export function fetchAutomationStatus(
  connection: AutomationConnection,
  signal?: AbortSignal,
): Promise<AutomationSnapshot> {
  return request(connection, AUTOMATION_STATUS_PATH, {
    method: "GET",
    signal,
  });
}

/**
 * Loads the bytes of a part that carries `media_id` instead of inline content.
 * Rejects bytes of another kind than the part announced.
 */
export async function fetchAutomationMedia(
  connection: AutomationConnection,
  chatId: string,
  mediaId: string,
  kind: MediaKind,
  signal?: AbortSignal,
): Promise<Blob> {
  const { apiKey, ...engine } = connection;
  const response = await fetch(
    buildApiUrl(engine, automationPath(chatId), { media_id: mediaId }),
    {
      method: "GET",
      signal,
      credentials: "same-origin",
      redirect: "error",
      cache: "no-store",
      headers: apiKey ? { Authorization: `Bearer ${apiKey}` } : {},
    },
  );
  if (!response.ok) {
    if (response.status === 404 || response.status === 410)
      throw new AutomationRequestError(
        response.status,
        "This media has expired or is no longer available.",
      );
    throw new AutomationRequestError(
      response.status,
      await errorMessage(response),
    );
  }
  const type = response.headers.get("Content-Type")?.split(";")[0].trim();
  if (mediaKind(type) !== kind)
    throw new AutomationRequestError(
      response.status,
      "The engine returned media of an unexpected type.",
    );
  const blob = await response.blob();
  return blob.type ? blob : new Blob([blob], { type });
}
