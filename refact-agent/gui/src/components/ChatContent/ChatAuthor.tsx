import classNames from "classnames";
import type { ReactNode } from "react";
import {
  isMessageAuthor,
  type MessageAuthor,
} from "../../services/refact/types";
import { Avatar, type AvatarKind } from "../ui";
import styles from "./ChatAuthor.module.css";

const clock = new Intl.DateTimeFormat(undefined, {
  hour: "numeric",
  minute: "2-digit",
});

export function ChatAuthor({
  author,
  className,
}: {
  author?: MessageAuthor;
  className?: string;
}) {
  if (!isMessageAuthor(author)) return null;
  return (
    <ChatAuthorByline
      compact
      name={author.name}
      kind="person"
      atMs={author.at_ms}
      className={className}
    />
  );
}

function MessageTime({ atMs }: { atMs?: number }) {
  if (atMs === undefined || !Number.isSafeInteger(atMs) || atMs < 0)
    return null;
  const sent = new Date(atMs);
  if (Number.isNaN(sent.getTime())) return null;
  return (
    <time dateTime={sent.toISOString()} title={sent.toLocaleString()}>
      {clock.format(sent)}
    </time>
  );
}

export function ChatAuthorByline({
  name,
  kind,
  atMs,
  className,
  compact = false,
}: {
  name: string;
  kind: AvatarKind;
  atMs?: number;
  className?: string;
  compact?: boolean;
}) {
  return (
    <span
      data-message-author=""
      className={classNames(
        styles.byline,
        compact && styles.compact,
        className,
      )}
    >
      <Avatar decorative kind={kind} name={name} size={compact ? "xs" : "sm"} />
      <bdi
        className={compact ? "rf-truncate" : undefined}
        title={kind === "person" ? name : undefined}
      >
        {name}
      </bdi>
      <MessageTime atMs={atMs} />
    </span>
  );
}

export function ConversationByline({
  name,
  kind = "agent",
  atMs,
  timestamp,
  children,
  actions,
  className,
}: {
  name: string;
  kind?: AvatarKind;
  atMs?: number;
  timestamp?: string;
  children?: ReactNode;
  actions?: ReactNode;
  className?: string;
}) {
  return (
    <div className={classNames(styles.conversation, className)}>
      <div className={styles.parties}>
        <ChatAuthorByline name={name} kind={kind} className={styles.sender} />
        {children}
      </div>
      {timestamp ? <time>{timestamp}</time> : <MessageTime atMs={atMs} />}
      {actions}
    </div>
  );
}
