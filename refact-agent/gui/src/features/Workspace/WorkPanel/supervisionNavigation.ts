import { useLayoutEffect, useRef, useSyncExternalStore } from "react";
import {
  accountKey,
  watchEventBusAccount,
} from "../../../services/refact/eventBus/account";

export const supervisionViews = [
  "attention",
  "causal",
  "work",
  "agents",
] as const;
export type SupervisionView = (typeof supervisionViews)[number];

export type SupervisionRequest = Readonly<{
  id: number;
  view: SupervisionView;
  /** Causality: the event to trace. Attention: the question to focus. */
  eventId?: string;
}>;

/** How long a request waits for the agent work section to mount. */
export const SUPERVISION_REQUEST_TTL_MS = 15_000;

type Pending = {
  request: SupervisionRequest;
  account: string;
  timer: ReturnType<typeof setTimeout>;
};

let pending: Pending | null = null;
let nextId = 0;
let unwatchAccount: (() => void) | null = null;
const listeners = new Set<() => void>();

function notify() {
  for (const listener of [...listeners]) listener();
}

function drop(): boolean {
  if (!pending) return false;
  clearTimeout(pending.timer);
  pending = null;
  return true;
}

function watchAccount() {
  if (unwatchAccount) return;
  // A request made for one signed-in account must never be acted on for
  // another: switching accounts discards whatever was still waiting.
  unwatchAccount = watchEventBusAccount(() => {
    if (pending && pending.account !== accountKey("") && drop()) notify();
  });
}

/**
 * Ask the agent work section to show a supervision view, optionally focused on
 * one event or question. Open the dock on the agents section first (the
 * existing workspace actions); this request then waits, once, for the section
 * to mount. Only the newest request is kept, it is consumed by exactly one
 * mounted section, and it expires after `SUPERVISION_REQUEST_TTL_MS` or when
 * the signed-in account changes.
 */
export function openSupervision(view: SupervisionView, eventId?: string): void {
  if (!supervisionViews.includes(view))
    throw new TypeError(`Unknown supervision view: ${String(view)}`);
  const trimmed = eventId?.trim();
  drop();
  const request: SupervisionRequest = {
    id: ++nextId,
    view,
    ...(trimmed ? { eventId: trimmed } : {}),
  };
  pending = {
    request,
    account: accountKey(""),
    timer: setTimeout(() => {
      if (pending?.request !== request) return;
      pending = null;
      notify();
    }, SUPERVISION_REQUEST_TTL_MS),
  };
  watchAccount();
  notify();
}

/** The request waiting to be consumed, without consuming it. */
export function peekSupervisionRequest(): SupervisionRequest | null {
  return pending?.request ?? null;
}

/**
 * Take the waiting request if it is still `id` and was made for the current
 * account. Returns null when another consumer already took it.
 */
export function consumeSupervisionRequest(
  id: number,
): SupervisionRequest | null {
  if (!pending || pending.request.id !== id) return null;
  const { request, account } = pending;
  drop();
  notify();
  return account === accountKey("") ? request : null;
}

export function subscribeSupervisionRequests(listener: () => void) {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

/** Drop any waiting request. For tests and sign-out paths. */
export function resetSupervisionRequests() {
  if (drop()) notify();
}

/**
 * Hand each supervision request to `onRequest` exactly once while mounted,
 * including a request made before mounting. The request is also returned
 * while it waits, so the first paint can already show the requested view.
 */
export function useSupervisionRequest(
  onRequest: (request: SupervisionRequest) => void,
): SupervisionRequest | null {
  const request = useSyncExternalStore(
    subscribeSupervisionRequests,
    peekSupervisionRequest,
    peekSupervisionRequest,
  );
  const handler = useRef(onRequest);
  useLayoutEffect(() => {
    handler.current = onRequest;
  });
  useLayoutEffect(() => {
    if (!request) return;
    const consumed = consumeSupervisionRequest(request.id);
    if (consumed) handler.current(consumed);
  }, [request]);
  return request;
}
