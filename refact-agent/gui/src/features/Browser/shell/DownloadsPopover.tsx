import { useId } from "react";
import { X } from "lucide-react";
import { visibleText } from "../../../components/ChatContent/ToolCard/safeText";
import { Badge, Button, IconButton, Popover } from "../../../components/ui";
import { useCopyToClipboard } from "../../../hooks/useCopyToClipboard";
import { browserShellErrorMessage } from "../../../services/refact/browserShellApi";
import {
  useCancelDownloadMutation,
  useRemoveDownloadMutation,
} from "../../../services/refact/browserShell/downloads";
import type { ShellDownload } from "../../../services/refact/browserShellEvents";
import { formatBytes } from "../../Performance/performanceFormatters";
import { useSaveDownload } from "./useSaveDownload";
import styles from "./Downloads.module.css";

const states: Record<ShellDownload["state"], string> = {
  in_progress: "Downloading",
  completed: "Completed",
  canceled: "Canceled",
  interrupted: "Interrupted",
};

function DownloadItem({ download }: { download: ShellDownload }) {
  const { download_id, state, available, received_bytes, total_bytes } =
    download;
  const [cancel, cancelResult] = useCancelDownloadMutation();
  const [remove, removeResult] = useRemoveDownloadMutation();
  const {
    save,
    saving,
    error: saveError,
    needsConfirmation,
    dismissWarning,
  } = useSaveDownload(download);
  const copy = useCopyToClipboard();
  const inProgress = state === "in_progress";
  const total =
    total_bytes !== null && total_bytes > 0 ? total_bytes : undefined;
  const filename = visibleText(download.filename) || "Unnamed download";
  const origin = visibleText(download.origin);
  const mutationError = cancelResult.error ?? removeResult.error;
  const error =
    saveError ??
    (mutationError
      ? visibleText(browserShellErrorMessage(mutationError))
      : null);

  return (
    <li className={styles.item}>
      <div className={styles.itemTitle}>
        <span className="rf-truncate" title={filename}>
          {filename}
        </span>
        {download.actor === "agent" && (
          <Badge tone="muted" size="xs">
            agent
          </Badge>
        )}
      </div>
      {origin && (
        <span className={`${styles.meta} rf-truncate`} title={origin}>
          {origin}
        </span>
      )}
      <div className={styles.meta}>
        <span>{states[state]}</span>
        <span>
          {inProgress && total !== undefined
            ? `${formatBytes(received_bytes)} / ${formatBytes(total)}`
            : formatBytes(received_bytes)}
        </span>
        {state === "completed" && !available && (
          <span>No longer available</span>
        )}
      </div>
      {inProgress && (
        <progress
          className={styles.bar}
          aria-label="Download progress"
          value={
            total === undefined ? undefined : Math.min(received_bytes, total)
          }
          max={total}
        />
      )}
      {download.error && (
        <span className={styles.meta}>{visibleText(download.error)}</span>
      )}
      <div className={styles.actions}>
        {state === "completed" && available && (
          <Button
            type="button"
            size="sm"
            variant="soft"
            loading={saving}
            onClick={() => void save()}
          >
            Save to this computer
          </Button>
        )}
        {inProgress ? (
          <Button
            type="button"
            size="sm"
            variant="ghost"
            loading={cancelResult.isLoading}
            onClick={() => void cancel({ download_id })}
          >
            Cancel
          </Button>
        ) : (
          <Button
            type="button"
            size="sm"
            variant="ghost"
            loading={removeResult.isLoading}
            disabled={saving}
            onClick={() => void remove({ download_id })}
          >
            Remove
          </Button>
        )}
        {download.url && (
          <Button
            type="button"
            size="sm"
            variant="ghost"
            onClick={() => copy(download.url)}
          >
            Copy link
          </Button>
        )}
      </div>
      {needsConfirmation && (
        <>
          <p className={styles.meta} role="alert">
            This download is over 200 MB. Saving here loads the entire file into
            memory.
          </p>
          <div className={styles.actions}>
            <Button
              type="button"
              size="sm"
              variant="soft"
              onClick={() => void save(true)}
            >
              Save anyway
            </Button>
            <Button
              type="button"
              size="sm"
              variant="ghost"
              onClick={dismissWarning}
            >
              Cancel
            </Button>
          </div>
        </>
      )}
      {error && (
        <p className={styles.meta} role="alert">
          {error}
        </p>
      )}
    </li>
  );
}

export function DownloadsPopover({
  downloads,
}: {
  downloads: ShellDownload[];
}) {
  const headingId = useId();
  return (
    <section aria-labelledby={headingId} className={styles.panel}>
      <header className={styles.header}>
        <h2 id={headingId}>Downloads</h2>
        <Popover.Close asChild>
          <IconButton size="sm" icon={X} aria-label="Close downloads" />
        </Popover.Close>
      </header>
      <ul role="list" className={styles.items}>
        {downloads.map((item) => (
          <DownloadItem key={item.download_id} download={item} />
        ))}
      </ul>
      <p className={styles.meta}>
        Saved copies are removed from the engine after 1 hour
      </p>
    </section>
  );
}
