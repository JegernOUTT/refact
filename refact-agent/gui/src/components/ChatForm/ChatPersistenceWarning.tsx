import { useEffect, useState } from "react";
import { Callout } from "@radix-ui/themes";
import {
  isChatPersistence,
  type ChatPersistence,
} from "../../services/refact/eventBus/protocol";
import { useBusTopic } from "../../services/refact/eventBus/store";

const UNSAVED_WARNING_MS = 30_000;

export function ChatPersistenceWarning({ chatId }: { chatId: string }) {
  const [status, setStatus] = useState<ChatPersistence>();
  const [expired, setExpired] = useState<number>();
  useBusTopic({ topic: "chat.persistence", chat_id: chatId }, (frame) => {
    if (frame.type === "unavailable") {
      setStatus(undefined);
    } else if (isChatPersistence(frame.payload)) {
      const next = frame.payload;
      setStatus((current) => {
        if (frame.type === "snapshot") return next;
        if (current && current.incarnation !== next.incarnation) return current;
        if (current && next.live_version < current.live_version) return current;
        return next;
      });
    }
  });

  const pendingSince = status?.pending_since;
  useEffect(() => {
    setExpired(undefined);
    if (pendingSince == null) return;
    const remaining = UNSAVED_WARNING_MS - (Date.now() - pendingSince);
    if (remaining <= 0) {
      setExpired(pendingSince);
      return;
    }
    const timeout = setTimeout(() => setExpired(pendingSince), remaining);
    return () => clearTimeout(timeout);
  }, [pendingSince, status?.incarnation]);

  if (status?.status === "failed") {
    return (
      <Callout.Root color="orange" role="status">
        <Callout.Text>
          {status.reason === "source_conflict"
            ? "This chat changed on disk. Your current changes are still in memory and have not been saved."
            : "Could not save this chat. Its current changes are still in memory."}
        </Callout.Text>
      </Callout.Root>
    );
  }

  if (
    status?.status !== "pending" ||
    pendingSince == null ||
    pendingSince !== expired
  )
    return null;
  return (
    <Callout.Root color="orange" role="status">
      <Callout.Text>This chat has unsaved changes.</Callout.Text>
    </Callout.Root>
  );
}
