import { useEffect, useRef, useState } from "react";
import { useStore } from "react-redux";
import type { AppStore } from "../../app/store";
import {
  AutomationRequestError,
  fetchAutomationMedia,
  mediaKind,
  type AutomationFeedPart,
  type MediaKind,
} from "./automation";
import { automationConnection, automationScope } from "./automationStore";

const useAppStore = useStore.withTypes<AppStore>();

export type PartView =
  | { kind: "text"; text: string }
  | { kind: MediaKind; inline: string; mime: string }
  | { kind: MediaKind; mediaId: string; mime: string }
  | { kind: "pending" }
  | { kind: "unavailable"; reason: string };

const READY_STATES = new Set(["ready", "complete", "completed", "done"]);
const FAILED_STATES = new Set([
  "failed",
  "error",
  "unavailable",
  "expired",
  "cancelled",
  "partial",
]);

/** How one evidence part can be shown: inline, by reference, or not (yet). */
export function partView(part: AutomationFeedPart): PartView {
  const mime = part.m_type;
  const kind = mediaKind(mime);
  if (kind && mime) {
    if (part.m_content) return { kind, inline: part.m_content, mime };
    if (part.media_id) return { kind, mediaId: part.media_id, mime };
  } else if (
    typeof part.m_content === "string" &&
    (mime === undefined || mime === "text" || mime.startsWith("text/"))
  ) {
    return { kind: "text", text: part.m_content };
  }
  if (FAILED_STATES.has(part.state) || part.reason)
    return {
      kind: "unavailable",
      reason:
        part.reason ??
        (part.state === "expired"
          ? "This media has expired."
          : `This ${kind ?? "part"} is ${part.state}.`),
    };
  if (READY_STATES.has(part.state))
    return { kind: "unavailable", reason: "No preview is available." };
  return { kind: "pending" };
}

function canCreateObjectUrl() {
  return (
    typeof URL !== "undefined" && typeof URL.createObjectURL === "function"
  );
}

function revoke(url: string | undefined) {
  if (url?.startsWith("blob:") && typeof URL.revokeObjectURL === "function")
    URL.revokeObjectURL(url);
}

function readAsDataUrl(blob: Blob): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () =>
      typeof reader.result === "string"
        ? resolve(reader.result)
        : reject(new Error("Could not read media."));
    reader.onerror = () => reject(new Error("Could not read media."));
    reader.readAsDataURL(blob);
  });
}

function blobUrl(blob: Blob): Promise<string> {
  return canCreateObjectUrl()
    ? Promise.resolve(URL.createObjectURL(blob))
    : readAsDataUrl(blob);
}

function base64Blob(base64: string, mime: string): Blob | null {
  try {
    const binary = atob(base64);
    const bytes = new Uint8Array(binary.length);
    for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i);
    return new Blob([bytes], { type: mime });
  } catch {
    return null;
  }
}

/**
 * A playable/viewable URL for inline base64 media. Images use a data URL;
 * videos are decoded once into a revocable object URL so large clips are not
 * re-parsed on every render.
 */
export function useInlineMediaUrl(
  kind: MediaKind,
  base64: string,
  mime: string,
): string | null {
  const dataUrl = `data:${mime};base64,${base64}`;
  const decode = kind === "video" && canCreateObjectUrl();
  const [objectUrl, setObjectUrl] = useState<string | null>(null);
  useEffect(() => {
    if (!decode) return;
    const blob = base64Blob(base64, mime);
    if (!blob) {
      setObjectUrl(null);
      return;
    }
    const created = URL.createObjectURL(blob);
    setObjectUrl(created);
    return () => revoke(created);
  }, [decode, base64, mime]);
  return decode ? objectUrl : dataUrl;
}

type CachedMedia = {
  refs: number;
  url?: string;
  promise?: Promise<string>;
  controller?: AbortController;
};

// Shared by every card showing the same bytes; released with the last viewer.
const mediaCache = new Map<string, CachedMedia>();

function release(key: string, entry: CachedMedia) {
  entry.refs -= 1;
  if (entry.refs > 0 || mediaCache.get(key) !== entry) return;
  mediaCache.delete(key);
  entry.controller?.abort();
  revoke(entry.url);
}

export type LazyMedia = {
  status: "idle" | "loading" | "ready" | "error";
  url?: string;
  error?: string;
  retry: () => void;
};

/**
 * Fetches referenced media with the chat's credentials when `enabled`.
 * Identity changes produce a different cache key, never another account's URL.
 */
export function useLazyMedia(
  chatId: string,
  mediaId: string,
  kind: MediaKind,
  enabled: boolean,
): LazyMedia {
  const store = useAppStore();
  const [attempt, setAttempt] = useState(0);
  const [state, setState] = useState<Omit<LazyMedia, "retry">>({
    status: "idle",
  });
  useEffect(() => {
    if (!enabled) return;
    const appState = store.getState();
    const key = JSON.stringify([
      automationScope(appState),
      chatId,
      mediaId,
      kind,
    ]);
    let entry = mediaCache.get(key);
    if (!entry) {
      entry = { refs: 0 };
      mediaCache.set(key, entry);
    }
    entry.refs += 1;
    const cached = entry;
    let alive = true;
    if (cached.url) {
      setState({ status: "ready", url: cached.url });
    } else {
      setState({ status: "loading" });
      if (!cached.promise) {
        const controller = new AbortController();
        cached.controller = controller;
        cached.promise = fetchAutomationMedia(
          automationConnection(appState),
          chatId,
          mediaId,
          kind,
          controller.signal,
        )
          .then(blobUrl)
          .then((url) => {
            if (mediaCache.get(key) !== cached) revoke(url);
            else cached.url = url;
            return url;
          });
        cached.promise.catch(() => {
          // A failed load must not poison later retries.
          if (mediaCache.get(key) === cached && !cached.url)
            cached.promise = undefined;
        });
      }
      cached.promise.then(
        (url) => {
          if (alive) setState({ status: "ready", url });
        },
        (error: unknown) => {
          if (!alive) return;
          setState({
            status: "error",
            error:
              error instanceof AutomationRequestError
                ? error.message
                : "Could not load this media.",
          });
        },
      );
    }
    return () => {
      alive = false;
      release(key, cached);
    };
  }, [store, chatId, mediaId, kind, enabled, attempt]);
  const retry = useRef(() => setAttempt((value) => value + 1)).current;
  return { ...state, retry };
}

/** True once the element has been near the viewport (or IO is unavailable). */
export function useSeen<T extends Element>(): [
  (node: T | null) => void,
  boolean,
] {
  const [node, setNode] = useState<T | null>(null);
  const [seen, setSeen] = useState(
    () => typeof IntersectionObserver === "undefined",
  );
  useEffect(() => {
    if (seen || !node) return;
    const observer = new IntersectionObserver(
      (entries) => {
        if (entries.some((entry) => entry.isIntersecting)) setSeen(true);
      },
      { rootMargin: "200px" },
    );
    observer.observe(node);
    return () => observer.disconnect();
  }, [node, seen]);
  return [setNode, seen];
}

/** Test hook. */
export function clearFeedMediaCache() {
  for (const [key, entry] of mediaCache) {
    mediaCache.delete(key);
    entry.controller?.abort();
    revoke(entry.url);
  }
}
