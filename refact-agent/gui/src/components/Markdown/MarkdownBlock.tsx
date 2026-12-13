import { useEffect, useRef, useState, type ReactNode } from "react";
import classNames from "classnames";
import { IconButton, Tooltip, type IconButtonProps } from "../ui";
import styles from "./MarkdownBlock.module.css";

export function BlockAction({
  tooltip,
  ...props
}: IconButtonProps & { tooltip?: string }) {
  return (
    <Tooltip content={tooltip ?? props["aria-label"]}>
      <IconButton {...props} size="sm" variant="ghost" />
    </Tooltip>
  );
}

const MIN_ACTION_RAIL_HEIGHT = 180;

export function MarkdownBlock({
  children,
  actions,
  className,
  previewHeight,
  previewWidth,
}: {
  children: ReactNode;
  previewHeight?: number;
  previewWidth?: number;
  actions?: ReactNode;
  className?: string;
}) {
  const block = useRef<HTMLDivElement>(null);
  const [fittedShort, setFittedShort] = useState(false);
  useEffect(() => {
    if (!previewWidth || !previewHeight || !block.current) return;
    const observer = new ResizeObserver(([entry]) => {
      const ratio = entry.contentRect.width / previewWidth;
      setFittedShort(previewHeight * ratio < MIN_ACTION_RAIL_HEIGHT);
    });
    observer.observe(block.current);
    return () => observer.disconnect();
  }, [previewHeight, previewWidth]);
  const compactActions =
    previewHeight !== undefined &&
    (previewHeight < MIN_ACTION_RAIL_HEIGHT || (previewWidth && fittedShort));
  return (
    <div ref={block} className={classNames(styles.block, className)}>
      <div className={styles.body}>{children}</div>
      {actions && (
        <div
          className={classNames(
            styles.actions,
            compactActions && styles.compact,
          )}
        >
          {actions}
        </div>
      )}
    </div>
  );
}
