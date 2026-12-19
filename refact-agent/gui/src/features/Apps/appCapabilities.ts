import { isRecord } from "../../utils/isRecord";
import {
  AppBridgeError,
  toJsonRecord,
  type AppSubscriptionUpdate,
} from "./appSdk";

export const APP_MAX_SUBSCRIPTIONS = 8;
export const APP_SUBSCRIPTION_INTERVAL_MS = {
  min: 2_000,
  max: 300_000,
  default: 10_000,
} as const;
export const APP_SUBSCRIPTION_MAX_ERRORS = 3;
export const APP_MAX_PRESENTATION_CHARS = 64_000;
const MAX_ERROR_MESSAGE = 200;
const VIEW_RE = /^[A-Za-z0-9_.:-]{1,128}$/;
const RECIPE_RE = /^[A-Za-z0-9_.:-]{1,128}$/;
const TERMINAL = new Set([
  "denied",
  "not_found",
  "invalid_request",
  "unsupported",
  "conflict",
  "too_large",
]);

// Codes a host may name explicitly in an error body (`{"error": ..., "code": ...}`).
const HOST_CODES = new Set([
  "denied",
  "not_found",
  "conflict",
  "invalid_request",
  "too_large",
  "rate_limited",
  "unavailable",
]);

const DEFAULT_MESSAGES: Record<string, string> = {
  denied: "The host denied this request",
  not_found: "Not found",
  conflict: "The app revision changed; reload the app",
  invalid_request: "The host rejected this request",
  too_large: "The request is too large",
  rate_limited: "Too many requests; try again later",
  unavailable: "The app host is unavailable",
  failed: "The request failed",
};

function boundedText(value: unknown): string | undefined {
  if (typeof value !== "string") return undefined;
  // eslint-disable-next-line no-control-regex
  const text = value.replace(/[\u0000-\u001f\u007f]+/g, " ").trim();
  if (!text) return undefined;
  return text.length > MAX_ERROR_MESSAGE
    ? `${text.slice(0, MAX_ERROR_MESSAGE - 1)}…`
    : text;
}

/** Maps an `/v1/apps/commands` failure to a frame-safe error code and bounded detail. */
export function appCapabilityFailure(error: unknown): AppBridgeError {
  if (error instanceof AppBridgeError) return error;
  const status = isRecord(error) ? error.status : undefined;
  const data = isRecord(error) ? error.data : undefined;
  const detail = isRecord(data)
    ? boundedText(data.detail) ??
      boundedText(data.error) ??
      boundedText(data.message)
    : boundedText(data);
  let code = "failed";
  if (status === 401 || status === 403) code = "denied";
  else if (status === 404) code = "not_found";
  else if (status === 409) code = "conflict";
  else if (status === 400 || status === 422) code = "invalid_request";
  else if (status === 413) code = "too_large";
  else if (status === 429) code = "rate_limited";
  else if (status === "FETCH_ERROR" || status === "TIMEOUT_ERROR")
    code = "unavailable";
  if (
    isRecord(data) &&
    typeof data.code === "string" &&
    HOST_CODES.has(data.code)
  )
    code = data.code;
  return new AppBridgeError(code, detail ?? DEFAULT_MESSAGES[code]);
}

export function isTerminalAppFailure(code: string): boolean {
  return TERMINAL.has(code);
}

export type AppRecipeProposal = {
  kind: "recipe_request";
  recipe_id: string;
  arguments: Record<string, unknown>;
};

/** A broker `call` reply proposing a recipe; it is never executed by the frame. */
export function parseAppRecipeProposal(
  value: unknown,
): AppRecipeProposal | null {
  if (
    !isRecord(value) ||
    value.kind !== "recipe_request" ||
    typeof value.recipe_id !== "string" ||
    !RECIPE_RE.test(value.recipe_id)
  )
    return null;
  const args = toJsonRecord(value.arguments ?? {});
  if (!args) return null;
  return {
    kind: "recipe_request",
    recipe_id: value.recipe_id,
    arguments: args,
  };
}

export type AppPresentation = {
  view?: string;
  selection?: unknown;
  filters?: Record<string, unknown>;
  annotation?: string;
};

/** Validates agent `present` event data; unknown keys are dropped. */
export function parseAppPresentation(value: unknown): AppPresentation | null {
  const data = toJsonRecord(value, APP_MAX_PRESENTATION_CHARS);
  if (!data) return null;
  const out: AppPresentation = {};
  if (data.view !== undefined) {
    if (typeof data.view !== "string" || !VIEW_RE.test(data.view)) return null;
    out.view = data.view;
  }
  if (data.selection !== undefined) out.selection = data.selection;
  if (data.filters !== undefined) {
    if (!isRecord(data.filters)) return null;
    out.filters = data.filters;
  }
  if (data.annotation !== undefined) {
    if (typeof data.annotation !== "string" || data.annotation.length > 4000)
      return null;
    out.annotation = data.annotation;
  }
  return Object.keys(out).length > 0 ? out : null;
}

export function clampSubscriptionInterval(value: number | undefined): number {
  const { min, max, default: fallback } = APP_SUBSCRIPTION_INTERVAL_MS;
  if (value === undefined || !Number.isFinite(value)) return fallback;
  return Math.min(max, Math.max(min, Math.floor(value)));
}

export type AppSubscriptionHost<I extends object> = {
  /** The live view identity, or null while the lease is suspended. */
  identity: () => I | null;
  visible: () => boolean;
  fetch: (
    identity: I,
    resource: string,
    options: Record<string, unknown>,
  ) => Promise<unknown>;
  deliver: (subscription: string, update: AppSubscriptionUpdate) => void;
};

type Subscription<I> = {
  id: string;
  identity: I;
  resource: string;
  options: Record<string, unknown>;
  interval: number;
  last: string | undefined;
  errors: number;
  timer: ReturnType<typeof setTimeout> | undefined;
  ended: boolean;
};

function fingerprint(value: unknown): string | undefined {
  try {
    if (
      isRecord(value) &&
      value.schema_version === 1 &&
      typeof value.resource === "string" &&
      "data" in value
    ) {
      const stable = { ...value };
      delete stable.generated_at_ms;
      return JSON.stringify(stable);
    }
    return JSON.stringify(value);
  } catch {
    return undefined;
  }
}

/**
 * Host-owned resource polling for one app view. Subscriptions are bound to the
 * identity that opened them: a replaced view ends them, a suspended lease or a
 * hidden view pauses them, and nothing fetched under an old identity is delivered.
 */
export class AppSubscriptions<I extends object> {
  private seq = 0;
  private readonly active = new Map<string, Subscription<I>>();
  private disposed = false;

  constructor(private readonly host: AppSubscriptionHost<I>) {}

  get size(): number {
    return this.active.size;
  }

  async open(
    resource: string,
    options: Record<string, unknown>,
    intervalMs?: number,
  ): Promise<{ subscription: string; data: unknown }> {
    const identity = this.host.identity();
    if (this.disposed || !identity)
      throw new AppBridgeError(
        "unavailable",
        "App view connection is not ready",
      );
    if (this.active.size >= APP_MAX_SUBSCRIPTIONS)
      throw new AppBridgeError(
        "busy",
        `At most ${APP_MAX_SUBSCRIPTIONS} subscriptions per view`,
      );
    this.seq += 1;
    const sub: Subscription<I> = {
      id: `s${this.seq}`,
      identity,
      resource,
      options,
      interval: clampSubscriptionInterval(intervalMs),
      last: undefined,
      errors: 0,
      timer: undefined,
      ended: false,
    };
    this.active.set(sub.id, sub);
    let data: unknown;
    try {
      data = await this.host.fetch(identity, resource, options);
    } catch (error) {
      this.release(sub);
      throw appCapabilityFailure(error);
    }
    if (sub.ended)
      throw new AppBridgeError("unavailable", "Subscription closed");
    const current = this.host.identity();
    if (current !== identity) {
      this.release(sub);
      throw current === null
        ? new AppBridgeError("unavailable", "App view connection was lost")
        : new AppBridgeError("view_replaced", "The app view was replaced");
    }
    sub.last = fingerprint(data);
    this.schedule(sub);
    return { subscription: sub.id, data };
  }

  revoke(resource: string) {
    for (const sub of this.active.values()) {
      if (sub.resource === resource || sub.resource === `refact.${resource}`)
        this.end(sub, "denied", "Chat access revoked");
    }
  }

  close(id: string): boolean {
    const sub = this.active.get(id);
    if (!sub) return false;
    this.release(sub);
    return true;
  }

  /** Ends every subscription, telling the frame why; used on detach and denial. */
  endAll(code: string, message: string): void {
    for (const sub of Array.from(this.active.values()))
      this.end(sub, code, message);
  }

  dispose(code = "unavailable", message = "App view closed"): void {
    this.endAll(code, message);
    this.disposed = true;
  }

  private release(sub: Subscription<I>) {
    sub.ended = true;
    if (sub.timer !== undefined) clearTimeout(sub.timer);
    sub.timer = undefined;
    this.active.delete(sub.id);
  }

  private end(sub: Subscription<I>, code: string, message: string) {
    if (sub.ended) return;
    this.release(sub);
    this.host.deliver(sub.id, { type: "end", error: { code, message } });
  }

  private schedule(sub: Subscription<I>) {
    if (sub.ended || this.disposed) return;
    sub.timer = setTimeout(() => {
      sub.timer = undefined;
      void this.tick(sub);
    }, sub.interval);
  }

  private replaced(sub: Subscription<I>): boolean {
    const current = this.host.identity();
    if (current === null || current === sub.identity) return false;
    this.end(sub, "view_replaced", "The app view was replaced");
    return true;
  }

  /** False once `sub` ended or its view was replaced (re-read after every await). */
  private live(sub: Subscription<I>): boolean {
    return !sub.ended && !this.replaced(sub);
  }

  private async tick(sub: Subscription<I>) {
    if (!this.live(sub)) return;
    if (this.host.identity() === null || !this.host.visible()) {
      this.schedule(sub);
      return;
    }
    let data: unknown;
    try {
      data = await this.host.fetch(sub.identity, sub.resource, sub.options);
    } catch (error) {
      if (!this.live(sub)) return;
      if (this.host.identity() === null) {
        this.schedule(sub);
        return;
      }
      const failure = appCapabilityFailure(error);
      sub.errors += 1;
      if (
        isTerminalAppFailure(failure.code) ||
        sub.errors >= APP_SUBSCRIPTION_MAX_ERRORS
      ) {
        this.end(sub, failure.code, failure.message);
        return;
      }
      this.host.deliver(sub.id, {
        type: "error",
        error: { code: failure.code, message: failure.message },
      });
      this.schedule(sub);
      return;
    }
    if (!this.live(sub)) return;
    if (this.host.identity() !== sub.identity) {
      this.schedule(sub);
      return;
    }
    sub.errors = 0;
    const next = fingerprint(data);
    if (next === undefined || next !== sub.last) {
      sub.last = next;
      this.host.deliver(sub.id, { type: "data", data });
    }
    this.schedule(sub);
  }
}
