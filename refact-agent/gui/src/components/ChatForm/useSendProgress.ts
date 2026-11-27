import { useEffect, useState } from "react";
import { usePendingSubmissions } from "../../features/Chat/PendingSubmission";

const SEND_PROGRESS_DELAY_MS = 300;

export function useSendProgress(chatId: string, enabled: boolean) {
  const { submissions } = usePendingSubmissions(chatId);
  const pending = enabled
    ? submissions.find(
        ({ phase }) => phase === "preparing" || phase === "sending",
      )
    : undefined;
  const id = pending?.id;
  const [visibleId, setVisibleId] = useState<string>();

  useEffect(() => {
    if (!id) return;
    const timeout = setTimeout(() => setVisibleId(id), SEND_PROGRESS_DELAY_MS);
    return () => clearTimeout(timeout);
  }, [id]);

  return {
    pending: pending !== undefined,
    sendLabel:
      pending && id === visibleId
        ? pending.phase === "preparing"
          ? "Preparing message…"
          : "Sending message…"
        : undefined,
  };
}
