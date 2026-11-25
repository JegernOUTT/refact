import { useEffect, type RefObject } from "react";

export function focusPrimary(container: HTMLElement): boolean {
  const primary = container.querySelector<HTMLElement>("[data-autofocus]");
  if (!primary) return false;
  primary.focus({ preventScroll: true });
  if (primary instanceof HTMLInputElement) primary.select();
  return true;
}

// For a prompt that replaces another while the modal stays open: the old focused control is gone, so focus sits on the page body or the panel.
export function useAutofocusOnMount(root: RefObject<HTMLElement>) {
  useEffect(() => {
    const element = root.current;
    const panel = element?.closest("[data-tab-modal]");
    if (!element || !panel) return;
    const active = document.activeElement;
    if (active && active !== document.body && !panel.contains(active)) return;
    focusPrimary(element);
  }, [root]);
}
