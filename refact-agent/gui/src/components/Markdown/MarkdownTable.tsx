import classNames from "classnames";
import { useRef, type ComponentPropsWithoutRef } from "react";
import type { ExtraProps } from "react-markdown";
import styles from "./Markdown.module.css";
import {
  anchorHostIdentity,
  useAnchorHost,
} from "../../features/Collaboration/AnchorsHost";
import { TableAnchors } from "../../features/Collaboration/AnchorsInline";
import anchorStyles from "../../features/Collaboration/Anchors.module.css";

export function MarkdownTable({
  node,
  className,
  ...props
}: ComponentPropsWithoutRef<"table"> & ExtraProps) {
  // Only a committed chat message wrapped in an anchoring scope offers row
  // discussions; every other Markdown surface renders the plain table.
  const anchorHost = useAnchorHost();
  const scrollRef = useRef<HTMLDivElement>(null);
  const table = (
    <div
      ref={scrollRef}
      className={styles.tableScroll}
      role="region"
      aria-label="Table"
      tabIndex={0}
    >
      <table {...props} className={classNames(styles.table, className)} />
    </div>
  );
  if (!anchorHost || !node) return table;
  return (
    <div className={anchorStyles.tableHost}>
      {table}
      <TableAnchors
        key={anchorHostIdentity(anchorHost)}
        host={anchorHost}
        node={node}
        scrollRef={scrollRef}
      />
    </div>
  );
}
