import { useEffect, useId, useRef, useState } from "react";
import { Download } from "lucide-react";
import { Badge, IconButton, Popover } from "../../../components/ui";
import { useAppSelector } from "../../../hooks";
import type { ShellDownload } from "../../../services/refact/browserShellEvents";
import {
  selectShellDownloads,
  selectShellRuntimeId,
} from "./browserShellSlice";
import { DownloadsPopover } from "./DownloadsPopover";
import { useShellCommand } from "./shellCommands";
import type { ShellTabProps } from "./types";
import styles from "./Downloads.module.css";

export type DownloadsButtonProps = ShellTabProps;

function ProgressRing({ items }: { items: ShellDownload[] }) {
  if (!items.length) return null;
  const totals = items.reduce(
    (acc, item) => ({
      known: acc.known && item.total_bytes !== null && item.total_bytes > 0,
      received:
        acc.received + Math.min(item.received_bytes, item.total_bytes ?? 0),
      total: acc.total + (item.total_bytes ?? 0),
    }),
    { known: true, received: 0, total: 0 },
  );
  const percent = totals.known
    ? Math.round((100 * totals.received) / totals.total)
    : undefined;
  return (
    <svg
      className={styles.ring}
      viewBox="0 0 28 28"
      role="progressbar"
      aria-label="Downloads in progress"
      aria-valuenow={percent}
    >
      <circle className={styles.ringTrack} cx="14" cy="14" r="12" />
      <circle
        className={
          percent === undefined ? styles.indeterminate : styles.ringValue
        }
        cx="14"
        cy="14"
        r="12"
        pathLength="100"
        strokeDasharray={`${percent ?? 25} 100`}
      />
    </svg>
  );
}

export function DownloadsButton({ runtimeId }: DownloadsButtonProps) {
  return <RuntimeDownloadsButton key={runtimeId} runtimeId={runtimeId} />;
}

function RuntimeDownloadsButton({
  runtimeId,
}: Pick<ShellTabProps, "runtimeId">) {
  const downloads = useAppSelector((state) =>
    selectShellDownloads(state, runtimeId),
  );
  const liveRuntimeId = useAppSelector(selectShellRuntimeId);
  const [open, setOpen] = useState(false);
  const seen = useRef(new Set<string>());
  const seeded = useRef(false);
  const returnFocus = useRef<() => void>();
  const badgeId = useId();
  const completed = downloads.filter((item) => item.state === "completed");
  const hasDownloads = downloads.length > 0;
  const active = downloads.filter((item) => item.state === "in_progress");
  const unread =
    open || !seeded.current
      ? 0
      : completed.filter((item) => !seen.current.has(item.download_id)).length;
  useEffect(() => {
    if (!hasDownloads) setOpen(false);
    const initialSnapshot =
      !seeded.current && runtimeId !== null && liveRuntimeId === runtimeId;
    if (initialSnapshot) seeded.current = true;
    if (initialSnapshot || open) {
      for (const item of downloads) {
        if (item.state === "completed") seen.current.add(item.download_id);
      }
    }
  }, [open, downloads, hasDownloads, runtimeId, liveRuntimeId]);
  useShellCommand(
    "openDownloads",
    (focus) => {
      returnFocus.current = focus;
      setOpen(true);
    },
    hasDownloads,
  );
  if (!hasDownloads) return null;
  return (
    <Popover open={open} onOpenChange={setOpen} responsive={false}>
      <div className={styles.trigger}>
        <Popover.Trigger asChild>
          <IconButton
            aria-label="Downloads"
            aria-describedby={unread > 0 ? badgeId : undefined}
            icon={Download}
            size="sm"
          />
        </Popover.Trigger>
        <ProgressRing items={active} />
        {unread > 0 && (
          <>
            <Badge
              className={styles.unread}
              size="xs"
              tone="accent"
              aria-hidden="true"
            >
              {unread > 9 ? "9+" : unread}
            </Badge>
            <span id={badgeId} hidden>
              {unread} new completed {unread === 1 ? "download" : "downloads"}
            </span>
          </>
        )}
      </div>
      <Popover.Content
        align="end"
        onCloseAutoFocus={(event) => {
          const focus = returnFocus.current;
          returnFocus.current = undefined;
          if (focus) {
            event.preventDefault();
            focus();
          }
        }}
      >
        <DownloadsPopover downloads={downloads} />
      </Popover.Content>
    </Popover>
  );
}
