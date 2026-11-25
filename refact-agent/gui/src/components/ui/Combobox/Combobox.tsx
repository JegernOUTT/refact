import React from "react";
import {
  Combobox as AriakitCombobox,
  ComboboxItem,
  ComboboxPopover,
  useComboboxStore,
} from "@ariakit/react";
import classNames from "classnames";
import { Check, ChevronDown } from "lucide-react";

import { Portal } from "../../Portal";
import { Icon } from "../Icon";
import { useIsInsideModalOverlay } from "../ModalOverlayContext";
import { overlayStyle } from "../overlayTypes";
import type { OverlaySide } from "../overlayTypes";
import styles from "./Combobox.module.css";

export interface ComboboxItemOption {
  value: string;
  label?: React.ReactNode;
  disabled?: boolean;
}

export interface ComboboxProps
  extends Omit<
    React.ComponentPropsWithoutRef<"input">,
    "children" | "onChange" | "onSelect" | "value"
  > {
  items: ComboboxItemOption[];
  value: string;
  onValueChange: (value: string) => void;
  onSelect?: (item: ComboboxItemOption) => void;
  emptyLabel?: React.ReactNode;
  open?: boolean;
  onOpenChange?: (open: boolean) => void;
  filterItems?: boolean;
  selectValueOnClick?: boolean;
  inputRef?: React.Ref<HTMLInputElement>;
  unstyledControl?: boolean;
  onInputKeyDown?: (
    event: React.KeyboardEvent<HTMLInputElement>,
    activeItem: ComboboxItemOption | undefined,
  ) => void;
  maxWidth?: string;
  maxHeight?: string;
  side?: OverlaySide;
  align?: "start" | "end";
}

export function Combobox({
  align = "start",
  className,
  emptyLabel = "No matches",
  items,
  filterItems = true,
  inputRef,
  open: controlledOpen,
  onOpenChange,
  onInputKeyDown,
  onKeyDown,
  selectValueOnClick,
  unstyledControl = false,
  maxHeight,
  maxWidth,
  onSelect,
  onValueChange,
  placeholder = "Search…",
  side = "bottom",
  value,
  ...props
}: ComboboxProps) {
  const isInsideModalOverlay = useIsInsideModalOverlay();
  const store = useComboboxStore({
    defaultOpen: false,
    open: controlledOpen,
    setOpen: onOpenChange,
    placement: `${side}-${align}`,
    value,
    setValue: onValueChange,
  });
  const open = store.useState("open");
  const matches = React.useMemo(() => {
    const normalizedValue = value.trim().toLocaleLowerCase();

    if (!filterItems || !normalizedValue) {
      return items;
    }

    return items.filter((item) =>
      item.value.toLocaleLowerCase().includes(normalizedValue),
    );
  }, [filterItems, items, value]);

  React.useEffect(() => {
    if (controlledOpen === undefined)
      store.setOpen(matches.length > 0 && value.length > 0);
  }, [controlledOpen, matches.length, store, value.length]);

  return (
    <div className={styles.root}>
      <div
        className={classNames(
          styles.control,
          unstyledControl && styles.unstyled,
        )}
        data-open={open ? "true" : undefined}
      >
        <AriakitCombobox
          {...props}
          store={store}
          ref={inputRef}
          showOnMouseDown={controlledOpen === undefined}
          onKeyDown={(event) => {
            onKeyDown?.(event);
            if (event.defaultPrevented || !onInputKeyDown) return;
            const activeValue = store.item(store.getState().activeId)?.value;
            onInputKeyDown(
              event,
              open
                ? matches.find((item) => item.value === activeValue)
                : undefined,
            );
          }}
          className={classNames(styles.input, className)}
          placeholder={placeholder}
        />
        {!unstyledControl && <Icon icon={ChevronDown} size="sm" tone="muted" />}
      </div>
      <Portal>
        <ComboboxPopover
          store={store}
          className={classNames(
            styles.popover,
            isInsideModalOverlay && styles.popoverInModal,
          )}
          gutter={8}
          sameWidth
          style={overlayStyle(maxWidth, maxHeight)}
        >
          {matches.length > 0 ? (
            matches.map((item) => (
              <ComboboxItem
                key={item.value}
                className={styles.item}
                data-selected={item.value === value ? "true" : undefined}
                disabled={item.disabled}
                focusOnHover
                value={item.value}
                setValueOnClick={selectValueOnClick}
                onClick={() => {
                  onSelect?.(item);
                  store.hide();
                }}
              >
                <span className={styles.itemLabel}>
                  {item.label ?? item.value}
                </span>
                {item.value === value ? (
                  <Icon icon={Check} size="sm" tone="accent" />
                ) : null}
              </ComboboxItem>
            ))
          ) : (
            <div className={styles.empty}>{emptyLabel}</div>
          )}
        </ComboboxPopover>
      </Portal>
    </div>
  );
}
