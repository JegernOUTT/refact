import { useCallback, useEffect, useRef } from "react";
import { useBusTopic } from "../../services/refact/eventBus/store";
import {
  isChatCollaborationSignal,
  type ProjectionFrame,
} from "../../services/refact/eventBus/protocol";

/** Minimum spacing between refreshes, so presence bursts and reconnects stay bounded. */
export const COLLABORATION_REFRESH_SPACING_MS = 250;

/**
 * Calls `refresh` whenever the chat's collaboration state may have changed: on the first cut after
 * subscribing, on every revision or presence invalidation, and after a reconnect or gap recovery
 * (each connection takes a fresh cut). The bus carries no collaboration data, so `refresh` must
 * refetch the authorized snapshot over HTTP. Calls are coalesced to at most one per
 * `COLLABORATION_REFRESH_SPACING_MS`; a pending call is dropped when the chat changes or the
 * component unmounts. A denied or unavailable lane never refreshes, so keep HTTP polling as the
 * fallback. An empty `chatId` disables the subscription.
 */
export function useCollaborationEvents(
  chatId: string,
  refresh: () => void,
): void {
  const latest = useRef(refresh);
  latest.current = refresh;
  const current = useRef(chatId);
  current.current = chatId;
  const timer = useRef<ReturnType<typeof setTimeout>>();
  const lastRefreshAt = useRef<number>();

  useEffect(
    () => () => {
      clearTimeout(timer.current);
      timer.current = undefined;
      lastRefreshAt.current = undefined;
    },
    [chatId],
  );

  const onFrame = useCallback((frame: ProjectionFrame) => {
    if (frame.type !== "snapshot" && frame.type !== "delta") return;
    if (!isChatCollaborationSignal(frame.payload)) return;
    const chat = frame.scope.kind === "project" ? frame.scope.chat_id : "";
    if (!chat || chat !== current.current || timer.current !== undefined)
      return;
    const previous = lastRefreshAt.current;
    const wait =
      previous === undefined
        ? 0
        : Math.max(0, previous + COLLABORATION_REFRESH_SPACING_MS - Date.now());
    timer.current = setTimeout(() => {
      timer.current = undefined;
      if (current.current !== chat) return;
      lastRefreshAt.current = Date.now();
      latest.current();
    }, wait);
  }, []);

  useBusTopic(
    chatId ? { topic: "chat.collaboration", chat_id: chatId } : undefined,
    onFrame,
  );
}
