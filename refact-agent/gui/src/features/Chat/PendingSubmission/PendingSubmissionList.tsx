import { useState } from "react";
import { ChatAuthor } from "../../../components/ChatContent/ChatAuthor";
import { Button } from "../../../components/ui";
import { useAppSelector } from "../../../hooks/useAppSelector";
import { useCopyToClipboard } from "../../../hooks/useCopyToClipboard";
import { selectRuntimeById } from "../Thread/selectors";
import { usePendingSubmissions } from "./usePendingSubmissions";
import styles from "./PendingSubmissionList.module.css";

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
  const warnings = submissions.filter(
    ({ phase }) => phase === "failed" || phase === "unknown",
  );
  const previews = submissions.filter(
    ({ author, phase }) =>
      author && (phase === "preparing" || phase === "sending"),
  );
  if (warnings.length === 0 && !engineFailure && previews.length === 0)
    return null;

  return (
    <ul
      className={styles.list}
      aria-label={
        previews.length ? "Message delivery" : "Message delivery warnings"
      }
    >
      {previews.map((item) => (
        <li key={item.id} className={styles.preview}>
          <ChatAuthor author={item.author} />
          <span className={styles.status}>
            {item.phase === "preparing" ? "Preparing…" : "Sending…"}
          </span>
          <span className="rf-truncate">{item.text}</span>
          {item.attachmentCount > 0 && (
            <span className={styles.status}>
              {item.attachmentCount}{" "}
              {item.attachmentCount === 1 ? "attachment" : "attachments"}
            </span>
          )}
        </li>
      ))}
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
      {warnings.map((item) => (
        <li key={item.id} className={styles.item}>
          <ChatAuthor author={item.author} />
          <div className={styles.status} role="status">
            {item.phase === "failed"
              ? "Message not sent"
              : "Delivery not confirmed. Check the chat before sending again."}
            {item.detail && <div>{item.detail}</div>}
          </div>
          {item.text && <div className={styles.text}>{item.text}</div>}
          {item.attachmentCount > 0 && (
            <div className={styles.status}>
              {item.attachmentCount}{" "}
              {item.attachmentCount === 1 ? "attachment" : "attachments"}
            </div>
          )}
          <div className={styles.actions}>
            {item.text.trim() && (
              <Button size="sm" type="button" onClick={() => copy(item.text)}>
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
        </li>
      ))}
    </ul>
  );
}
