import { useAppSelector } from "../../hooks/useAppSelector";
import {
  selectEffectiveMaxContextTokensById,
  selectLastAssistantMessageById,
  selectLastAssistantMessageWithTokensById,
  useThreadId,
} from "../../features/Chat/Thread";
import { createSelector } from "@reduxjs/toolkit";
import type { RootState } from "../../app/store";
import {
  getCacheCreationTokens,
  getCacheReadTokens,
} from "../../utils/calculateUsageInputTokens";

// Keep the last reported context size while the newest turn has no usage.
const selectContextTokensById = createSelector(
  [selectLastAssistantMessageWithTokensById],
  (message) => {
    const usage = message?.usage;
    return usage
      ? usage.prompt_tokens +
          getCacheCreationTokens(usage) +
          getCacheReadTokens(usage)
      : 0;
  },
);

// Server-executed tools can temporarily inflate the reported token count.
const selectSuppressContextWarningsById = createSelector(
  [
    (state: RootState, chatId: string) =>
      selectLastAssistantMessageById(state, chatId)?.server_executed_tools,
    (state: RootState, chatId: string) =>
      selectLastAssistantMessageById(state, chatId)?.tool_calls,
  ],
  (serverTools, toolCalls) =>
    Boolean(serverTools?.length) ||
    Boolean(toolCalls?.some((call) => call.id?.startsWith("srvtoolu_"))),
);

// Only threshold crossings affect composer controls. Changes to the displayed
// token count are handled by the usage counter, not by the composer itself.
export const selectContextPressureById = createSelector(
  [
    selectContextTokensById,
    selectEffectiveMaxContextTokensById,
    selectSuppressContextWarningsById,
  ],
  (tokens, max, suppress) => {
    const percentage = !suppress && max ? (tokens / max) * 100 : 0;
    return percentage >= 97 ? "full" : percentage >= 85 ? "warning" : "normal";
  },
);

export function useContextPressure() {
  const chatId = useThreadId();
  const pressure = useAppSelector((state) =>
    selectContextPressureById(state, chatId),
  );
  return {
    isContextFull: pressure === "full",
    isWarning: pressure !== "normal",
  };
}

export function useUsageCounter() {
  const chatId = useThreadId();
  const currentSessionTokens = useAppSelector((state) =>
    selectContextTokensById(state, chatId),
  );
  const maxContextTokens =
    useAppSelector((state) =>
      selectEffectiveMaxContextTokensById(state, chatId),
    ) ?? 0;
  const pressure = useAppSelector((state) =>
    selectContextPressureById(state, chatId),
  );
  return {
    currentSessionTokens,
    maxContextTokens,
    isOverflown: pressure === "full",
    isWarning: pressure !== "normal",
  };
}
