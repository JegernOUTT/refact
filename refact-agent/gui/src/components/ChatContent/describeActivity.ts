import type { ChatMessages } from "../../services/refact/types";
import {
  CHAT_ACTIVITY,
  unresolvedActivityCalls,
  type ChatActivity,
} from "../../utils/chatActivity";
import { hasThinkingText } from "./ChatContentDisplayItems";
import { scriptArgs } from "./ToolCard/pythonDisplay";
import { shortText } from "./ToolCard/safeText";

export function describeActivity(
  messages: ChatMessages,
  activity: ChatActivity,
) {
  if (activity === "running_tools" || activity === "running_command") {
    const calls = unresolvedActivityCalls(messages);
    const args = calls.length === 1 ? calls[0]?.function?.arguments : undefined;
    const description =
      typeof args === "string"
        ? scriptArgs(args).description?.trim()
        : undefined;
    if (description) return { label: shortText(description).shown };
  }
  if (activity === "working") {
    for (let i = messages.length - 1; i >= 0; i--) {
      const message = messages[i];
      if (message.role === "user" || message.role === "tool") break;
      if (message.role !== "assistant") continue;
      if (Boolean(message.finish_reason) || Boolean(message.tool_calls?.length))
        break;
      if (message.content?.trim())
        return { label: "Writing a reply", phase: "writing" };
      if (
        Boolean(message.reasoning_content?.trim()) ||
        hasThinkingText(message)
      )
        return { label: "Thinking", phase: "thinking" };
      break;
    }
  }
  return {
    label:
      activity === "idle" ? "Latest messages" : CHAT_ACTIVITY[activity].label,
  };
}
