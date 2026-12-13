import { useContext, useLayoutEffect, useRef } from "react";
import { InlineActivityContext, THINKING } from "./useInlineActivity";
import { ArrowDownToLine } from "lucide-react";
import { CHAT_ACTIVITY, type ChatActivity } from "../../utils/chatActivity";
import { Icon, IconButton } from "../ui";
import { LogoAnimation } from "../LogoAnimation/LogoAnimation";
import styles from "./TrajectoryActivity.module.css";

export function InlineActivity({
  toolId,
  thinking,
}: {
  toolId?: string;
  thinking: boolean;
}) {
  const report = useContext(InlineActivityContext);
  const ref = useRef<HTMLSpanElement>(null);
  useLayoutEffect(() => {
    const node = ref.current;
    const owner = thinking ? THINKING : toolId;
    if (
      !owner ||
      !node ||
      !report ||
      typeof IntersectionObserver === "undefined"
    )
      return;
    let mounted = true;
    const observer = new IntersectionObserver(
      (entries) => {
        const entry = entries.at(-1);
        if (mounted && entry) report(owner, entry.intersectionRatio > 0);
      },
      { threshold: [0, 0.01] },
    );
    observer.observe(node);
    return () => {
      mounted = false;
      observer.disconnect();
      report(owner, false);
    };
  }, [report, toolId, thinking]);
  return (
    <span ref={ref} className={styles.inline}>
      <LogoAnimation compact isStreaming isWaiting={false} />
    </span>
  );
}

type Props = {
  activity: ChatActivity;
  description: string;
  agentName?: string;
  compression?: string;
  inline?: boolean;
  onFollow?: () => void;
};

export function TrajectoryActivity({
  activity,
  description,
  agentName,
  compression,
  inline,
  onFollow,
}: Props) {
  const state = CHAT_ACTIVITY[activity];
  const busy = Boolean(compression) || state.status === "in_progress";
  if (!onFollow && (!busy || inline)) return null;
  const waiting = !compression && activity.startsWith("waiting_");
  const label =
    compression ??
    (busy && agentName ? `${agentName} · ${description}` : description);
  return (
    <div
      className={onFollow ? styles.follow : styles.tail}
      data-testid={onFollow ? "trajectory-follow" : "trajectory-tail"}
      data-activity={activity}
      data-inline={inline ? true : undefined}
    >
      {!inline && (
        <>
          <span className={styles.mark} aria-hidden="true">
            {busy ? (
              <LogoAnimation
                compact
                isStreaming={!waiting}
                isWaiting={waiting}
              />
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
        </>
      )}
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
