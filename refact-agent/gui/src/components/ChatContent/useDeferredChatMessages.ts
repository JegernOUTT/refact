import { createContext, useContext, useEffect, useState } from "react";
import { useStore } from "react-redux";
import type { AppStore } from "../../app/store";
import { useAppSelector } from "../../hooks/useAppSelector";
import { normalizeMessage } from "../../features/Chat/Thread/reducer";
import { selectChatHistoryById } from "../../features/Chat/Thread/selectors";
import { sameSettingsConnection } from "../../features/Chat/Thread/versionedSettings";
import { fetchChatMessageDetail } from "../../services/refact/chatMessageDetail";
import type { ToolResult } from "../../services/refact";

export const LatestScript = createContext<string | null | undefined>(undefined);
const ToolRunExpanded = createContext<boolean | null>(null);
export const ToolRunExpandedProvider = ToolRunExpanded.Provider;

export function useDeferredToolOutput(
  chatId: string,
  compact: ToolResult | undefined,
  open: boolean,
) {
  const groupOpen = useContext(ToolRunExpanded);
  const store = useStore.withTypes<AppStore>()();
  const revision = useAppSelector(
    (state) => selectChatHistoryById(state, chatId)?.revision,
  );
  const scope = useAppSelector((state) => state.config);
  const project = useAppSelector((state) => state.current_project);
  const [attempt, setAttempt] = useState(0);
  const enabled =
    groupOpen !== false && open && compact?.deferred_output === true;
  const [detail, setDetail] = useState<{
    row: ToolResult;
    revision: typeof revision;
    scope: typeof scope;
    project: typeof project;
    chatId: string;
    value?: ToolResult;
    error?: string;
  }>();
  useEffect(() => {
    setDetail(undefined);
    if (!enabled || !compact.message_id) return;
    const controller = new AbortController();
    const original = store.getState();
    const identity = { row: compact, revision, scope, project, chatId };
    const current = () =>
      !controller.signal.aborted &&
      sameSettingsConnection(original, store.getState()) &&
      selectChatHistoryById(store.getState(), chatId)?.revision === revision;
    void fetchChatMessageDetail(
      original,
      chatId,
      compact.message_id,
      controller.signal,
    )
      .then((message) => {
        if (!current()) return;
        const value = normalizeMessage(message);
        if (
          value.role !== "tool" ||
          value.tool_call_id !== compact.tool_call_id ||
          value.deferred_output === true
        )
          throw new Error("The engine returned the wrong tool output.");
        const content = value.content;
        const result: ToolResult =
          typeof content === "string"
            ? { ...value, content }
            : { ...value, content };
        setDetail({ ...identity, value: result });
      })
      .catch((cause: unknown) => {
        if (current())
          setDetail({
            ...identity,
            error:
              cause instanceof Error
                ? cause.message
                : "Could not load tool output.",
          });
      });
    return () => controller.abort();
  }, [attempt, chatId, compact, enabled, project, revision, scope, store]);
  const visible =
    enabled &&
    detail?.row === compact &&
    detail.revision === revision &&
    detail.scope === scope &&
    detail.project === project &&
    detail.chatId === chatId
      ? detail
      : undefined;
  return {
    enabled,
    result: visible?.value,
    error: visible?.error,
    retry: () => setAttempt((n) => n + 1),
  };
}
