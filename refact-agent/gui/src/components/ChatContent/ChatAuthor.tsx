import classNames from "classnames";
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
  const sent = atMs === undefined ? null : new Date(atMs);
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
      {sent && (
        <time dateTime={sent.toISOString()} title={sent.toLocaleString()}>
          {clock.format(sent)}
        </time>
      )}
    </span>
  );
}
