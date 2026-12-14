import { createContext, useContext, useEffect, useMemo, useState } from "react";
import { useStore } from "react-redux";
import type { AppStore } from "../../app/store";
import { useAppSelector } from "../../hooks/useAppSelector";
import { normalizeMessage } from "../../features/Chat/Thread/reducer";
import { selectChatHistoryById } from "../../features/Chat/Thread/selectors";
import { sameSettingsConnection } from "../../features/Chat/Thread/versionedSettings";
import { fetchChatMessageDetail } from "../../services/refact/chatMessageDetail";
import type { ChatMessage, ToolResult } from "../../services/refact";
import { useChatSessionKey } from "./useChatReadingPosition";
import { getEventBusAccount } from "../../services/refact/eventBus/account";

export const LatestScript = createContext<string | null | undefined>(undefined);
const ToolRunExpanded = createContext<boolean | null>(null);
export const ToolRunExpandedProvider = ToolRunExpanded.Provider;

const MAX_DETAILS = 64;
const DETAIL_BYTES = 8 * 1024 * 1024;
type Detail = { value: ChatMessage; source?: object; bytes: number };
const details = new WeakMap<AppStore, Map<string, Detail>>();

function remember(
  store: AppStore,
  key: string,
  value: ChatMessage,
  source?: object,
) {
  const bytes = new TextEncoder().encode(JSON.stringify(value)).length;
  if (bytes > DETAIL_BYTES) return;
  const cache = details.get(store) ?? new Map<string, Detail>();
  cache.delete(key);
  let total = bytes;
  for (const entry of cache.values()) total += entry.bytes;
  for (const [old, entry] of cache) {
    if (total <= DETAIL_BYTES && cache.size < MAX_DETAILS) break;
    cache.delete(old);
    total -= entry.bytes;
  }
  cache.set(key, { value, source, bytes });
  details.set(store, cache);
}

export function useDeferredDetail(
  chatId: string,
  row: ChatMessage | ToolResult | undefined,
  role: ChatMessage["role"],
  messageIndex?: number,
) {
  const store = useStore.withTypes<AppStore>()();
  const session = useChatSessionKey(chatId, row !== undefined);
  const history = useAppSelector((state) =>
    selectChatHistoryById(state, chatId),
  );
  const revision = history?.revision;
  const positional =
    row && "deferred_history_row" in row && row.deferred_history_row === true;
  const index =
    messageIndex === undefined
      ? undefined
      : (history?.start ?? 0) + messageIndex;
  const id = row?.message_id;
  const callId = row && "tool_call_id" in row ? row.tool_call_id : undefined;
  const key =
    row &&
    JSON.stringify([session, revision, role, id, callId, index, positional]);
  // Without a revision, only the exact immutable source row is reusable.
  const source = revision ? undefined : row;
  const hit = useMemo(() => {
    const cached = key ? details.get(store)?.get(key) : undefined;
    return cached?.source === source ? cached?.value : undefined;
  }, [store, key, source]);
  const [detail, setDetail] = useState<{
    key: string;
    source?: object;
    value?: ChatMessage;
    error?: string;
  }>();
  const [attempt, setAttempt] = useState(0);
  useEffect(() => {
    setDetail(undefined);
    if (!key || hit) return;
    const target = positional
      ? revision && index !== undefined
        ? { index, revision }
        : undefined
      : id;
    if (!target) {
      setDetail({ key, source, error: "Message details are unavailable." });
      return;
    }
    const controller = new AbortController();
    const original = store.getState();
    const account = getEventBusAccount();
    const current = () => {
      const latest = store.getState();
      const cursor = selectChatHistoryById(latest, chatId);
      return (
        !controller.signal.aborted &&
        account === getEventBusAccount() &&
        sameSettingsConnection(original, latest) &&
        cursor?.revision === revision &&
        (!positional || cursor?.start === history?.start)
      );
    };
    void fetchChatMessageDetail(original, chatId, target, controller.signal)
      .then((message) => {
        if (!current()) return;
        if (
          message.deferred_output === true ||
          message.deferred_history_row === true ||
          (!positional &&
            (message.role !== role ||
              message.message_id !== id ||
              (callId !== undefined &&
                (!("tool_call_id" in message) ||
                  message.tool_call_id !== callId))))
        )
          throw new Error(
            role === "tool"
              ? "The engine returned the wrong tool output."
              : "The engine returned the wrong message details.",
          );
        const value = normalizeMessage(message);
        remember(store, key, value, source);
        setDetail({ key, source, value });
      })
      .catch((cause: unknown) => {
        if (current())
          setDetail({
            key,
            source,
            error:
              cause instanceof Error
                ? cause.message
                : "Could not load message details.",
          });
      });
    return () => controller.abort();
  }, [
    attempt,
    chatId,
    store,
    key,
    id,
    callId,
    role,
    positional,
    index,
    history?.start,
    revision,
    source,
    hit,
  ]);
  const visible =
    detail && detail.key === key && detail.source === source
      ? detail
      : undefined;
  return {
    value: hit ?? visible?.value,
    error: visible?.error,
    retry: () => setAttempt((n) => n + 1),
  };
}

export function useDeferredToolOutput(
  chatId: string,
  compact: ToolResult | undefined,
  open: boolean,
) {
  const groupOpen = useContext(ToolRunExpanded);
  const enabled =
    groupOpen !== false && open && compact?.deferred_output === true;
  const { value, error, retry } = useDeferredDetail(
    chatId,
    enabled ? compact : undefined,
    "tool",
  );
  const result = useMemo((): ToolResult | undefined => {
    if (value?.role !== "tool") return;
    const { content } = value;
    return typeof content === "string"
      ? { ...value, content }
      : { ...value, content };
  }, [value]);
  return { enabled, result, error, retry };
}
