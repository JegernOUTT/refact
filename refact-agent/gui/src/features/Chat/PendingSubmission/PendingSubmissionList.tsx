import { Button } from "../../../components/ui";
import { useCopyToClipboard } from "../../../hooks/useCopyToClipboard";
import type { PendingSubmission } from "./state";
import { usePendingSubmissions } from "./usePendingSubmissions";
import styles from "./PendingSubmissionList.module.css";

const STATUS: Record<PendingSubmission["phase"], string> = {
  preparing: "Preparing message…",
  sending: "Sending message…",
  queued: "Queued — not yet saved",
  saving: "Preparing submission — not yet saved",
  saved: "Saved — waiting for the message to appear",
  failed: "Message not sent",
  unknown: "Delivery not confirmed. Check the chat before sending again.",
};

export function PendingSubmissionList({ chatId }: { chatId: string }) {
  const { submissions, dismiss } = usePendingSubmissions(chatId);
  const copy = useCopyToClipboard();
  const visible = submissions.filter((item) => !item.queuedInEngine);
  if (visible.length === 0) return null;

  return (
    <ul className={styles.list} aria-label="Pending message submissions">
      {visible.map((item) => {
        const unconfirmed = item.phase === "failed" || item.phase === "unknown";
        return (
          <li key={item.id} className={styles.item}>
            <div className={styles.status} role="status">
              {STATUS[item.phase]}
              {item.detail && <div>{item.detail}</div>}
            </div>
            {!item.inTranscript && item.text && (
              <div className={styles.text}>{item.text}</div>
            )}
            {!item.inTranscript && item.imageCount > 0 && (
              <div className={styles.status}>
                {item.imageCount} image{" "}
                {item.imageCount === 1 ? "attachment" : "attachments"}
              </div>
            )}
            {unconfirmed && (
              <div className={styles.actions}>
                {item.text.trim() && (
                  <Button
                    size="sm"
                    type="button"
                    onClick={() => copy(item.text)}
                  >
                    Copy message text
                  </Button>
                )}
                <Button
                  size="sm"
                  type="button"
                  onClick={() => dismiss(item.id)}
                >
                  Dismiss
                </Button>
              </div>
            )}
          </li>
        );
      })}
    </ul>
  );
}
