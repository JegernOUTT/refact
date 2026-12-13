import { createContext, useContext } from "react";
import type { ToolResult } from "../../../services/refact/types";
import { ArchivedResults } from "../ArchivedResults";
import type { RootState } from "../../../app/store";
import { useThreadId } from "../../../features/Chat/Thread";
import {
  selectIsStreamingById,
  selectIsWaitingById,
  selectToolResultByThreadAndId,
  selectVisibleMessages,
} from "../../../features/Chat/Thread/selectors";
import { useAppSelector } from "../../../hooks/useAppSelector";

export function selectIsToolCallInFlight(
  state: RootState,
  threadId: string,
  toolCallId: string | undefined,
): boolean {
  if (
    !toolCallId ||
    !(
      selectIsStreamingById(state, threadId) ||
      selectIsWaitingById(state, threadId)
    )
  ) {
    return false;
  }
  const messages = selectVisibleMessages(state, threadId);
  for (let index = messages.length - 1; index >= 0; index--) {
    const message = messages[index];
    if (message.role === "user") return false;
    if (message.role === "assistant") {
      const owns = (call: { id?: string }) => call.id === toolCallId;
      return (
        message.tool_calls?.some(owns) === true ||
        message.server_executed_tools?.some(owns) === true
      );
    }
  }
  return false;
}

export const LoadedToolResult = createContext<ToolResult | undefined>(
  undefined,
);

export function useToolCallActivity(toolCallId?: string, threadId?: string) {
  const page = useContext(ArchivedResults);
  const loaded = useContext(LoadedToolResult);
  const contextThreadId = useThreadId();
  const resolvedThreadId = threadId ?? contextThreadId;
  const result = useAppSelector((state) =>
    selectToolResultByThreadAndId(state, resolvedThreadId, toolCallId),
  );
  const isRunning = useAppSelector(
    (state) =>
      !selectToolResultByThreadAndId(state, resolvedThreadId, toolCallId) &&
      selectIsToolCallInFlight(state, resolvedThreadId, toolCallId),
  );
  return {
    result:
      toolCallId && loaded?.tool_call_id === toolCallId
        ? loaded
        : page
          ? page.get(toolCallId ?? "")
          : result,
    isRunning: !page && isRunning,
    threadId: resolvedThreadId,
  };
}
