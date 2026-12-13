import classNames from "classnames";
import type { ComponentPropsWithoutRef } from "react";
import type { ExtraProps } from "react-markdown";
import styles from "./Markdown.module.css";

export function MarkdownTable({
  node: _node,
  className,
  ...props
}: ComponentPropsWithoutRef<"table"> & ExtraProps) {
  return (
    <div
      className={styles.tableScroll}
      role="region"
      aria-label="Table"
      tabIndex={0}
    >
      <table {...props} className={classNames(styles.table, className)} />
    </div>
  );
}
