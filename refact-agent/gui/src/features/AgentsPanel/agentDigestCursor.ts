import { useCallback, useState, useSyncExternalStore } from "react";

import type { RootState } from "../../app/store";
import { getEngineEndpointIdentity } from "../../services/refact/apiUrl";
import {
  getEventBusAccount,
  watchEventBusAccount,
} from "../../services/refact/eventBus/account";
import { resolveProjectRoot } from "../Chat/currentProject";

/**
 * Per-chat "last seen" cursors for the agents digest.
 *
 * Only an engine-recorded timestamp is stored, under a hashed account /
 * endpoint / project scope and a hashed chat id. No titles, ids, paths or
 * other roster content ever reach storage.
 */
export const DIGEST_CURSOR_STORAGE_PREFIX = "refact:agents-panel:last-seen:v1:";
export const MAX_DIGEST_CURSORS = 200;

type CursorEntry = [string, number];

/** cyrb53: a fast, well-distributed 53-bit string hash. */
export function hashIdentity(value: string): string {
  let h1 = 0xdeadbeef;
  let h2 = 0x41c6ce57;
  for (let index = 0; index < value.length; index += 1) {
    const code = value.charCodeAt(index);
    h1 = Math.imul(h1 ^ code, 2654435761);
    h2 = Math.imul(h2 ^ code, 1597334677);
  }
  h1 = Math.imul(h1 ^ (h1 >>> 16), 2246822507);
  h1 ^= Math.imul(h2 ^ (h2 >>> 13), 3266489909);
  h2 = Math.imul(h2 ^ (h2 >>> 16), 2246822507);
  h2 ^= Math.imul(h1 ^ (h1 >>> 13), 3266489909);
  return (4294967296 * (2097151 & h2) + (h1 >>> 0)).toString(36);
}

export type DigestScopeInput = {
  account: { role: string; id: string } | null;
  endpoint: string;
  projectId: string | null;
  projectRoot: string | null;
};

/** `null` when no project is known: read state then stays in memory only. */
export function digestScope(input: DigestScopeInput): string | null {
  const projectId = input.projectId?.trim() ? input.projectId.trim() : null;
  const projectRoot = input.projectRoot?.trim()
    ? input.projectRoot.trim()
    : null;
  if (!projectId && !projectRoot) return null;
  return hashIdentity(
    JSON.stringify([
      input.account ? [input.account.role, input.account.id] : null,
      input.endpoint,
      projectId,
      projectRoot,
    ]),
  );
}

export function selectAgentDigestScope(
  state: Pick<RootState, "config" | "current_project" | "eventBus">,
): string | null {
  const account = getEventBusAccount();
  const project = state.current_project;
  return digestScope({
    account: account ? { role: account.role, id: account.id } : null,
    endpoint: getEngineEndpointIdentity(state.config),
    projectId: state.eventBus.identity?.project_id ?? null,
    projectRoot:
      resolveProjectRoot(project.projectRoot, project.workspaceRoots) ||
      project.name ||
      null,
  });
}

function getStorage(): Storage | null {
  try {
    return typeof localStorage === "undefined" ? null : localStorage;
  } catch {
    return null;
  }
}

function isCursorEntry(value: unknown): value is CursorEntry {
  return (
    Array.isArray(value) &&
    value.length === 2 &&
    typeof value[0] === "string" &&
    value[0].length > 0 &&
    typeof value[1] === "number" &&
    Number.isFinite(value[1]) &&
    value[1] > 0
  );
}

function readEntries(scope: string): CursorEntry[] {
  const storage = getStorage();
  if (!storage) return [];
  try {
    const raw = storage.getItem(DIGEST_CURSOR_STORAGE_PREFIX + scope);
    if (!raw) return [];
    const parsed: unknown = JSON.parse(raw);
    if (
      typeof parsed !== "object" ||
      parsed === null ||
      !("v" in parsed) ||
      parsed.v !== 1 ||
      !("chats" in parsed) ||
      !Array.isArray(parsed.chats)
    )
      return [];
    const chats: unknown[] = parsed.chats;
    return chats.filter(isCursorEntry);
  } catch {
    return [];
  }
}

const chatKey = (chatId: string) => `c${hashIdentity(chatId)}`;

export function readDigestCursor(scope: string, chatId: string): number | null {
  const key = chatKey(chatId);
  const entry = readEntries(scope).find(([candidate]) => candidate === key);
  return entry ? entry[1] : null;
}

const listeners = new Set<() => void>();

function notify() {
  for (const listener of [...listeners]) listener();
}

function onStorage(event: StorageEvent) {
  if (event.key === null || event.key.startsWith(DIGEST_CURSOR_STORAGE_PREFIX))
    notify();
}

export function subscribeDigestCursors(listener: () => void): () => void {
  listeners.add(listener);
  if (listeners.size === 1 && typeof window !== "undefined")
    window.addEventListener("storage", onStorage);
  return () => {
    listeners.delete(listener);
    if (listeners.size === 0 && typeof window !== "undefined")
      window.removeEventListener("storage", onStorage);
  };
}

/**
 * Advances the cursor; it never moves backwards. Returns the stored value, or
 * `null` when storage is unavailable.
 */
export function writeDigestCursor(
  scope: string,
  chatId: string,
  seenAt: number,
): number | null {
  if (!Number.isFinite(seenAt) || seenAt <= 0) return null;
  const storage = getStorage();
  if (!storage) return null;
  const key = chatKey(chatId);
  const entries = readEntries(scope);
  const previous = entries.find(([candidate]) => candidate === key)?.[1];
  const next = previous === undefined ? seenAt : Math.max(previous, seenAt);
  const retained = entries
    .filter(([candidate]) => candidate !== key)
    .slice(-(MAX_DIGEST_CURSORS - 1));
  try {
    storage.setItem(
      DIGEST_CURSOR_STORAGE_PREFIX + scope,
      JSON.stringify({ v: 1, chats: [...retained, [key, next]] }),
    );
  } catch {
    return null;
  }
  notify();
  return next;
}

export type DigestCursorState = {
  cursor: number | null;
  /** Read state survives reloads for this account and project. */
  persistent: boolean;
  markRead: (watermark: number) => void;
};

export function useDigestCursor(
  scope: string | null,
  chatId: string,
): DigestCursorState {
  const account = useSyncExternalStore(
    watchEventBusAccount,
    getEventBusAccount,
  );
  const key = JSON.stringify([account?.role, account?.id, scope, chatId]);
  const [entry, setMemory] = useState<{ key: string; seenAt: number }>();
  const memory = entry?.key === key ? entry.seenAt : null;
  const stored = useSyncExternalStore(subscribeDigestCursors, () =>
    scope === null ? null : readDigestCursor(scope, chatId),
  );
  const markRead = useCallback(
    (watermark: number) => {
      if (
        scope !== null &&
        writeDigestCursor(scope, chatId, watermark) !== null
      )
        return;
      setMemory((previous) => ({
        key,
        seenAt:
          previous?.key === key
            ? Math.max(previous.seenAt, watermark)
            : watermark,
      }));
    },
    [scope, chatId, key],
  );
  const cursor =
    stored !== null && memory !== null
      ? Math.max(stored, memory)
      : stored ?? memory;
  return {
    cursor,
    persistent:
      scope !== null &&
      (memory === null || (stored !== null && stored >= memory)),
    markRead,
  };
}
