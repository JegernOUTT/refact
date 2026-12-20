import classNames from "classnames";
import type { ComponentPropsWithoutRef } from "react";
import type { ExtraProps } from "react-markdown";
import styles from "./Markdown.module.css";
import {
  anchorHostIdentity,
  useAnchorHost,
} from "../../features/Collaboration/AnchorsHost";
import { TableAnchors } from "../../features/Collaboration/AnchorsInline";

export function MarkdownTable({
  node,
  className,
  ...props
}: ComponentPropsWithoutRef<"table"> & ExtraProps) {
  // Only a committed chat message wrapped in an anchoring scope offers table
  // and row discussions; every other Markdown surface (streaming rows,
  // previews, public views) renders exactly this plain table.
  const anchorHost = useAnchorHost();
  const region: ComponentPropsWithoutRef<"div"> = {
    className: styles.tableScroll,
    role: "region",
    "aria-label": "Table",
    tabIndex: 0,
  };
  const table = { ...props, className: classNames(styles.table, className) };
  if (!anchorHost || !node)
    return (
      <div {...region}>
        <table {...table} />
      </div>
    );
  return (
    <TableAnchors
      key={anchorHostIdentity(anchorHost)}
      host={anchorHost}
      node={node}
      region={region}
      table={table}
    />
  );
}
