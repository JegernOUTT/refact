import { createContext, useContext, useMemo } from "react";
import type { ChatMessages, ToolResult } from "../../services/refact/types";

export type ResultIndex = ReadonlyMap<string, ToolResult>;
export const ArchivedResults = createContext<ResultIndex | undefined>(
  undefined,
);

export function indexResults(messages: ChatMessages): ResultIndex {
  const results = new Map<string, ToolResult>();
  for (const message of messages) {
    if (message.role !== "tool") continue;
    const { content } = message;
    results.set(
      message.tool_call_id,
      typeof content === "string"
        ? { ...message, content }
        : { ...message, content },
    );
  }
  return results;
}

export function useArchivedResults(ids: string[], recent: ToolResult[]) {
  const page = useContext(ArchivedResults);
  return useMemo(
    () => (page ? ids.flatMap((id) => page.get(id) ?? []) : recent),
    [page, ids, recent],
  );
}
