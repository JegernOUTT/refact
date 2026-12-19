import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useState,
  useSyncExternalStore,
} from "react";
import {
  accountKey,
  watchEventBusAccount,
} from "../../services/refact/eventBus/account";

/**
 * How much of the agent's grouped work the transcript shows. This is purely a
 * view choice: it never edits, hides or reorders chat history on the server.
 *
 * - `focus` keeps the conversation and everything that needs the reader
 *   (approvals, questions, failures, warnings, live and streaming work) and
 *   folds quiet, settled work groups behind a one-line marker.
 * - `standard` is the default transcript: work folds into collapsed summaries.
 * - `detailed` opens every work group.
 */
export const TRANSCRIPT_PRESENTATIONS = [
  "focus",
  "standard",
  "detailed",
] as const;
export type TranscriptPresentation = (typeof TRANSCRIPT_PRESENTATIONS)[number];
export const DEFAULT_TRANSCRIPT_PRESENTATION: TranscriptPresentation =
  "standard";

export const TRANSCRIPT_PRESENTATION_STORAGE_KEY =
  "refact:chat-ui:presentation:v1";

export function isTranscriptPresentation(
  value: unknown,
): value is TranscriptPresentation {
  return TRANSCRIPT_PRESENTATIONS.some((mode) => mode === value);
}

// Choices that could not be written to storage (private mode, quota) still
// apply for the rest of this session instead of silently snapping back.
const unsaved = new Map<string, TranscriptPresentation>();
const listeners = new Set<() => void>();

function preferenceKey() {
  return accountKey(TRANSCRIPT_PRESENTATION_STORAGE_KEY);
}

function storage(): Storage | null {
  try {
    return typeof window === "undefined" ? null : window.localStorage;
  } catch {
    return null;
  }
}

export function readTranscriptPresentation(): TranscriptPresentation {
  const key = preferenceKey();
  const pending = unsaved.get(key);
  if (pending) return pending;
  let stored: string | null = null;
  try {
    stored = storage()?.getItem(key) ?? null;
  } catch {
    stored = null;
  }
  return isTranscriptPresentation(stored)
    ? stored
    : DEFAULT_TRANSCRIPT_PRESENTATION;
}

export function writeTranscriptPresentation(mode: TranscriptPresentation) {
  const key = preferenceKey();
  let saved = false;
  try {
    const target = storage();
    if (target) {
      target.setItem(key, mode);
      saved = true;
    }
  } catch {
    saved = false;
  }
  if (saved) unsaved.delete(key);
  else unsaved.set(key, mode);
  for (const listener of [...listeners]) listener();
}

function subscribe(listener: () => void) {
  listeners.add(listener);
  const onStorage = (event: StorageEvent) => {
    if (event.key !== null && event.key !== preferenceKey()) return;
    unsaved.delete(preferenceKey());
    listener();
  };
  window.addEventListener("storage", onStorage);
  const unwatch = watchEventBusAccount(listener);
  return () => {
    listeners.delete(listener);
    window.removeEventListener("storage", onStorage);
    unwatch();
  };
}

/** The signed-in account's display preference, shared by every chat pane. */
export function useTranscriptPresentationPreference(): [
  TranscriptPresentation,
  (mode: TranscriptPresentation) => void,
] {
  const mode = useSyncExternalStore(
    subscribe,
    readTranscriptPresentation,
    () => DEFAULT_TRANSCRIPT_PRESENTATION,
  );
  return [mode, writeTranscriptPresentation];
}

export type TranscriptPresentationState = {
  mode: TranscriptPresentation;
  /**
   * The reader's own choice for one work group while this mode is active;
   * `undefined` means the group follows the mode default.
   */
  groupOpen: (key: string) => boolean | undefined;
  setGroupOpen: (key: string, open: boolean) => void;
};

const STANDARD_PRESENTATION: TranscriptPresentationState = {
  mode: DEFAULT_TRANSCRIPT_PRESENTATION,
  groupOpen: () => undefined,
  setGroupOpen: () => undefined,
};

export const TranscriptPresentationContext =
  createContext<TranscriptPresentationState>(STANDARD_PRESENTATION);

export function useTranscriptPresentation(): TranscriptPresentationState {
  return useContext(TranscriptPresentationContext);
}

const NO_OVERRIDES: ReadonlyMap<string, boolean> = new Map();

/**
 * Per-group disclosure for Focus and Detailed. It lives beside the transcript,
 * not in the persisted disclosure store, so leaving a mode restores exactly
 * what Standard showed before. Choices reset when the mode or chat changes.
 */
export function useTranscriptPresentationState(
  mode: TranscriptPresentation,
  scope: string,
): TranscriptPresentationState {
  const owner = `${scope}\u0000${mode}`;
  const [overrides, setOverrides] = useState<{
    owner: string;
    open: ReadonlyMap<string, boolean>;
  }>(() => ({ owner, open: NO_OVERRIDES }));
  const current = overrides.owner === owner ? overrides.open : NO_OVERRIDES;
  // Leaving the mode or chat discards its choices, so coming back starts from
  // the mode default rather than a stale per-group selection. This must not be
  // a render-phase update: React 18 then skips refreshing the transcript's
  // useSyncExternalStore snapshot, and a later switch back to the original
  // display is mistaken for "no change".
  useEffect(() => {
    setOverrides((previous) =>
      previous.owner === owner ? previous : { owner, open: NO_OVERRIDES },
    );
  }, [owner]);
  const setGroupOpen = useCallback(
    (key: string, open: boolean) =>
      setOverrides((previous) => {
        const base = previous.owner === owner ? previous.open : NO_OVERRIDES;
        if (base.get(key) === open && previous.owner === owner) return previous;
        const next = new Map(base);
        next.set(key, open);
        return { owner, open: next };
      }),
    [owner],
  );
  return useMemo(
    () => ({
      mode,
      groupOpen: (key: string) => current.get(key),
      setGroupOpen,
    }),
    [mode, current, setGroupOpen],
  );
}
