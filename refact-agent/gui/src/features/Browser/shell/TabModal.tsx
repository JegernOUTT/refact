import { FocusScope } from "@radix-ui/react-focus-scope";
import type { LucideIcon } from "lucide-react";
import { useRef, type MouseEvent, type ReactNode } from "react";
import { Icon } from "../../../components/ui";
import { focusPrimary } from "./tabModalFocus";
import styles from "./TabModal.module.css";

export type TabModalProps = {
  open: boolean;
  label: string;
  children: ReactNode;
};

const SHELL_SELECTOR = "[data-browser-shell]";

// Keystrokes meant for another part of the app must never be able to answer a page prompt.
function mayTakeFocus(layer: HTMLElement): boolean {
  const active = document.activeElement;
  if (!active || active === document.body) return true;
  return layer.closest(SHELL_SELECTOR)?.contains(active) ?? false;
}

function keepFocusInside(event: MouseEvent<HTMLDivElement>) {
  if (event.target === event.currentTarget) event.preventDefault();
}

function TabModalLayer({
  label,
  children,
}: Pick<TabModalProps, "label" | "children">) {
  const panelRef = useRef<HTMLDivElement>(null);
  const tookFocus = useRef(false);

  const takeFocus = (event: Event) => {
    const panel = panelRef.current;
    if (!panel) return;
    if (!mayTakeFocus(panel)) {
      event.preventDefault();
      return;
    }
    tookFocus.current = true;
    if (focusPrimary(panel)) event.preventDefault();
  };

  const restoreFocus = (event: Event) => {
    const active = document.activeElement;
    if (!tookFocus.current || (active && active !== document.body))
      event.preventDefault();
  };

  return (
    <div className={styles.scrim} onMouseDown={keepFocusInside}>
      <FocusScope
        asChild
        loop
        onMountAutoFocus={takeFocus}
        onUnmountAutoFocus={restoreFocus}
      >
        <div
          ref={panelRef}
          role="dialog"
          aria-modal="true"
          aria-label={label}
          tabIndex={-1}
          data-tab-modal=""
          className={styles.panel}
        >
          {children}
        </div>
      </FocusScope>
    </div>
  );
}

export function TabModal({ open, label, children }: TabModalProps) {
  if (!open) return null;
  return <TabModalLayer label={label}>{children}</TabModalLayer>;
}

export function TabModalTitle({
  icon,
  children,
}: {
  icon: LucideIcon;
  children: ReactNode;
}) {
  return (
    <h2 className={styles.title}>
      <span className={styles.titleIcon}>
        <Icon icon={icon} tone="muted" />
      </span>
      <span className={styles.titleText}>{children}</span>
    </h2>
  );
}

export function PageText({
  id,
  children,
}: {
  id?: string;
  children: ReactNode;
}) {
  return (
    <div id={id} className={styles.pageText}>
      {children}
    </div>
  );
}

export function TabModalBody({ children }: { children: ReactNode }) {
  return <div className={styles.body}>{children}</div>;
}

export function TabModalActions({ children }: { children: ReactNode }) {
  return <div className={styles.actions}>{children}</div>;
}
