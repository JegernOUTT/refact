import { Avatar } from "../../../../components/ui";
import {
  isChatAuthor,
  type ChatAuthor,
} from "../../../../services/refact/types";
import styles from "./Stream.module.css";

const VISIBLE_AUTHORS = 3;

export function ChatAuthorStack({ authors }: { authors?: ChatAuthor[] }) {
  if (!Array.isArray(authors) || !authors.length) return null;
  const byId = new Map<string, string>();
  for (const author of authors) {
    if (isChatAuthor(author)) byId.set(author.id, author.name);
  }
  if (!byId.size) return null;
  const label = `Authors: ${Array.from(byId.values()).join(", ")}`;
  return (
    <span
      className={styles.authorStack}
      role="img"
      aria-label={label}
      title={label}
    >
      {Array.from(byId)
        .slice(0, VISIBLE_AUTHORS)
        .map(([id, name]) => (
          <Avatar
            key={id}
            className={styles.authorAvatar}
            decorative
            kind="person"
            name={name}
            size="xs"
          />
        ))}
      {byId.size > VISIBLE_AUTHORS && (
        <span className={styles.authorCount}>
          +{byId.size - VISIBLE_AUTHORS}
        </span>
      )}
    </span>
  );
}
