import classNames from "classnames";
import {
  isMessageAuthor,
  type MessageAuthor,
} from "../../services/refact/types";
import { Avatar } from "../ui";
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
  const sent = new Date(author.at_ms);
  return (
    <span className={classNames(styles.byline, className)}>
      <Avatar decorative kind="person" name={author.name} size="xs" />
      <bdi className="rf-truncate" title={author.name}>
        {author.name}
      </bdi>
      <time dateTime={sent.toISOString()} title={sent.toLocaleString()}>
        {clock.format(sent)}
      </time>
    </span>
  );
}
