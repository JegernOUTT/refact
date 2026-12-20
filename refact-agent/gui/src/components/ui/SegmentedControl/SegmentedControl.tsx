import React from "react";
import classNames from "classnames";

import { Icon } from "../Icon";
import { Tooltip } from "../Tooltip";
import styles from "./SegmentedControl.module.css";

export interface SegmentedControlOption {
  value: string;
  label: React.ReactNode;
  disabled?: boolean;
  iconOnly?: boolean;
  ariaLabel?: string;
  tooltip?: string;
}

export interface SegmentedControlProps
  extends Omit<React.ComponentProps<"div">, "onChange"> {
  options: SegmentedControlOption[];
  value: string;
  onValueChange: (value: string) => void;
  size?: "sm" | "md";
  layout?: "fill" | "content";
  name?: string;
}

function isIconOnlyLabel(label: React.ReactNode): boolean {
  const children = React.Children.toArray(label);

  if (children.length !== 1) return false;

  const child = children[0];

  if (!React.isValidElement(child)) return false;

  return child.type === "svg" || child.type === Icon;
}

/**
 * Radiogroup pattern: each segment is a visually hidden `input[type=radio]`
 * paired with a styled `<span>` inside its `<label>`, so browsers and screen
 * readers get native radio semantics and arrow-key roving focus for free.
 * Focus is therefore owned by the input, and the visible ring is painted on
 * the sibling span via `.input:focus-visible + .label` in the stylesheet.
 */
export function SegmentedControl({
  className,
  layout = "fill",
  name,
  onValueChange,
  options,
  size = "md",
  style,
  value,
  ...props
}: SegmentedControlProps) {
  const fallbackName = React.useId();
  const groupName = name ?? fallbackName;
  const hasOptions = options.length > 0;
  const sharedIndicator = hasOptions && layout === "fill";
  const activeIndex = hasOptions
    ? Math.max(
        0,
        options.findIndex((option) => option.value === value),
      )
    : 0;

  return (
    <div
      {...props}
      aria-disabled={hasOptions ? props["aria-disabled"] : true}
      className={classNames(
        styles.root,
        styles[`size-${size}`],
        styles[`layout-${layout}`],
        className,
      )}
      data-layout={layout}
      role="radiogroup"
      style={
        {
          ...style,
          "--rf-segment-count": hasOptions ? options.length : 1,
          "--rf-segment-index": activeIndex,
        } as React.CSSProperties
      }
    >
      {sharedIndicator ? (
        <span aria-hidden="true" className={styles.indicator} />
      ) : null}
      {options.map((option) => {
        const iconOnly = option.iconOnly ?? isIconOnlyLabel(option.label);

        const segment = (
          <label key={option.value} className={styles.segment}>
            <input
              aria-label={
                option.ariaLabel ?? (iconOnly ? option.value : undefined)
              }
              checked={option.value === value}
              className={styles.input}
              disabled={option.disabled}
              name={groupName}
              type="radio"
              value={option.value}
              onChange={() => onValueChange(option.value)}
            />
            <span
              className={classNames(styles.label, {
                [styles.labelIconOnly]: iconOnly,
              })}
            >
              <span className={styles.content}>{option.label}</span>
            </span>
          </label>
        );
        return option.tooltip ? (
          <Tooltip key={option.value} content={option.tooltip}>
            {segment}
          </Tooltip>
        ) : (
          segment
        );
      })}
    </div>
  );
}
