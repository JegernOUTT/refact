import type { RootState } from "../../app/store";
import { selectApiKey } from "../../features/Config/configSlice";
import { buildApiUrlFromState } from "./apiUrl";
import type { ChatMessage } from "./types";

export async function fetchChatMessageDetail(
  state: RootState,
  chatId: string,
  target: string | { index: number; revision: string },
  signal: AbortSignal,
): Promise<ChatMessage> {
  const apiKey = selectApiKey(state);
  const response = await fetch(
    buildApiUrlFromState(
      state,
      typeof target === "string"
        ? `/v1/chats/${encodeURIComponent(
            chatId,
          )}/messages/${encodeURIComponent(target)}`
        : `/v1/chats/${encodeURIComponent(chatId)}/history/message`,
      typeof target === "string" ? undefined : target,
    ),
    {
      signal,
      headers: apiKey ? { Authorization: `Bearer ${apiKey}` } : undefined,
    },
  );
  if (!response.ok)
    throw new Error(`Could not load message details (${response.status}).`);
  const message: unknown = await response.json();
  if (
    !message ||
    typeof message !== "object" ||
    (typeof target === "string" &&
      (!("message_id" in message) || message.message_id !== target)) ||
    !("content" in message) ||
    !("role" in message) ||
    typeof message.role !== "string"
  ) {
    throw new Error("The engine returned invalid message details.");
  }
  return message as ChatMessage;
}
