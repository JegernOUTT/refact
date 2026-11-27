import { useState } from "react";
import { Button } from "../../../components/ui";
import { useAppSelector } from "../../../hooks/useAppSelector";
import { useCopyToClipboard } from "../../../hooks/useCopyToClipboard";
import { selectRuntimeById } from "../Thread/selectors";
import type { PendingSubmission } from "./state";
import { usePendingSubmissions } from "./usePendingSubmissions";
import styles from "./PendingSubmissionList.module.css";

const STATUS: Record<PendingSubmission["phase"], string> = {
  preparing: "Preparing message…",
  sending: "Sending message…",
  failed: "Message not sent",
  unknown: "Delivery not confirmed. Check the chat before sending again.",
};

export function PendingSubmissionList({ chatId }: { chatId: string }) {
  const { submissions, dismiss } = usePendingSubmissions(chatId);
  const copy = useCopyToClipboard();
  const rejection = useAppSelector((state) => {
    const receipts = selectRuntimeById(state, chatId)?.submission_receipts;
    return (
      receipts &&
      Object.values(receipts)
        .reverse()
        .find((receipt) => receipt.state === "rejected")
    );
  });
  const [dismissed, setDismissed] = useState<string>();
  const engineFailure =
    rejection &&
    rejection.requestId !== dismissed &&
    !submissions.some((item) => item.requestId === rejection.requestId)
      ? rejection
      : undefined;
  if (!submissions.length && !engineFailure) return null;

  return (
    <ul className={styles.list} aria-label="Pending message submissions">
      {engineFailure && (
        <li key={engineFailure.requestId} className={styles.item}>
          <div className={styles.status} role="status">
            The engine rejected this queued message.
            {engineFailure.reason && <div>{engineFailure.reason}</div>}
          </div>
          <div className={styles.actions}>
            <Button
              size="sm"
              type="button"
              onClick={() => setDismissed(engineFailure.requestId)}
            >
              Dismiss
            </Button>
          </div>
        </li>
      )}
      {submissions.map((item) => {
        const unconfirmed = item.phase === "failed" || item.phase === "unknown";
        return (
          <li key={item.id} className={styles.item}>
            <div className={styles.status} role="status">
              {STATUS[item.phase]}
              {item.detail && <div>{item.detail}</div>}
            </div>
            {item.text && <div className={styles.text}>{item.text}</div>}
            {item.imageCount > 0 && (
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
                  onClick={() => {
                    if (item.requestId) setDismissed(item.requestId);
                    dismiss(item.id);
                  }}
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
