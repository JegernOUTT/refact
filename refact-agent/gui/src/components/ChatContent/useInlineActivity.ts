import { createContext, useCallback, useMemo, useState } from "react";
import type { ChatMessages } from "../../services/refact/types";
import {
  unresolvedActivityCalls,
  type ChatActivity,
} from "../../utils/chatActivity";

export const THINKING = Symbol("thinking");
type Owner = string | typeof THINKING;
type Visibility = (owner: Owner, visible: boolean) => void;
export const InlineActivityContext = createContext<Visibility | null>(null);

export function useInlineActivity(
  messages: ChatMessages,
  activity: ChatActivity,
  phase?: string,
) {
  const [visible, setVisible] = useState<ReadonlySet<Owner>>(() => new Set());
  const report = useCallback<Visibility>((owner, showing) => {
    setVisible((current) => {
      if (current.has(owner) === showing) return current;
      const next = new Set(current);
      if (showing) next.add(owner);
      else next.delete(owner);
      return next;
    });
  }, []);
  const inline = useMemo(() => {
    if (!visible.size) return false;
    if (phase) return phase === "thinking" && visible.has(THINKING);
    if (
      activity !== "working" &&
      activity !== "running_tools" &&
      activity !== "running_command" &&
      !activity.startsWith("waiting_")
    )
      return false;
    const calls = unresolvedActivityCalls(messages);
    return (
      calls.length > 0 &&
      calls.every((call) => call?.id && visible.has(call.id))
    );
  }, [activity, messages, phase, visible]);
  return { inline, report };
}
