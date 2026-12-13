import { ArrowDownToLine } from "lucide-react";
import { CHAT_ACTIVITY, type ChatActivity } from "../../utils/chatActivity";
import { Icon, IconButton } from "../ui";
import { LogoAnimation } from "../LogoAnimation/LogoAnimation";
import styles from "./TrajectoryActivity.module.css";

type Props = {
  activity: ChatActivity;
  description: string;
  agentName?: string;
  compression?: string;
  onFollow?: () => void;
};

export function TrajectoryActivity({
  activity,
  description,
  agentName,
  compression,
  onFollow,
}: Props) {
  const state = CHAT_ACTIVITY[activity];
  const busy = Boolean(compression) || state.status === "in_progress";
  if (!onFollow && !busy) return null;
  const waiting = !compression && activity.startsWith("waiting_");
  const label =
    compression ??
    (busy && agentName ? `${agentName} · ${description}` : description);
  return (
    <div
      className={onFollow ? styles.follow : styles.tail}
      data-testid={onFollow ? "trajectory-follow" : "trajectory-tail"}
      data-activity={activity}
    >
      <span className={styles.mark} aria-hidden="true">
        {busy ? (
          <LogoAnimation compact isStreaming={!waiting} isWaiting={waiting} />
        ) : (
          <Icon icon={state.icon} tone={state.tone} size="sm" />
        )}
      </span>
      <span
        className={styles.label}
        title={label}
        role={onFollow ? undefined : "status"}
        data-testid={
          compression && !onFollow ? "compression-progress" : undefined
        }
      >
        {label}
      </span>
      {onFollow && (
        <IconButton
          size="sm"
          variant="plain"
          icon={ArrowDownToLine}
          aria-label={busy ? "Follow stream" : "Jump to latest"}
          title={busy ? "Follow stream" : "Jump to latest"}
          onClick={onFollow}
        />
      )}
    </div>
  );
}
