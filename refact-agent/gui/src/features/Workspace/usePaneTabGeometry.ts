import { useLayoutEffect, useRef, useState } from "react";

export const MIN_PANE_TAB_WIDTH = 60;

type Bounds = { left: number; right: number; top: number; bottom: number };
export type PaneTabBounds = Bounds & { id: string };
export type PaneTabSection = { id: string; left: number; width: number };

export function projectPaneTabGeometry(
  slot: Bounds,
  panes: PaneTabBounds[],
): PaneTabSection[] | null {
  if (slot.right <= slot.left || panes.length === 0) return null;
  const top = Math.min(...panes.map((pane) => pane.top));
  const ordered = panes
    .filter((pane) => Math.abs(pane.top - top) <= 1)
    .sort((a, b) => a.left - b.left);
  const first = ordered[0];
  if (
    ordered.some(
      (pane, index) =>
        ![pane.left, pane.right, pane.top, pane.bottom].every(
          Number.isFinite,
        ) ||
        pane.right <= pane.left ||
        pane.bottom <= pane.top ||
        Math.abs(pane.top - first.top) > 1 ||
        (index > 0 && pane.left < ordered[index - 1].right - 1),
    )
  )
    return null;
  const sections = ordered.map((pane, index) => {
    const left = Math.max(slot.left, pane.left);
    const right = Math.min(slot.right, ordered[index + 1]?.left ?? pane.right);
    return { id: pane.id, left: left - slot.left, width: right - left };
  });
  return sections.filter((section) => section.width >= MIN_PANE_TAB_WIDTH);
}

export function usePaneTabGeometry(
  groupId: string | null,
  leafSignature: string,
) {
  const slotRef = useRef<HTMLDivElement>(null);
  const [snapshot, setSnapshot] = useState<{
    source: string;
    sections: PaneTabSection[] | null;
    targets: Partial<Record<string, HTMLElement>>;
  }>();
  const source = JSON.stringify([groupId, leafSignature]);
  useLayoutEffect(() => {
    if (!groupId) return;
    let frame = 0;
    let structureChanged = true;
    let observer: ResizeObserver | undefined;
    let root: HTMLElement | undefined;
    let panes: HTMLElement[] = [];
    const ids = JSON.parse(leafSignature) as string[];
    const rootSelector = `[data-workspace-group-tab-id=${CSS.escape(groupId)}]`;
    const paneSelector = "[data-workspace-leaf-id], [data-pane-tab-header]";
    const onPaneAnimationComplete = (event: AnimationEvent) => {
      if (event.target instanceof HTMLElement && panes.includes(event.target))
        schedule();
    };
    const unbindAnimations = () => {
      root?.removeEventListener("animationend", onPaneAnimationComplete);
      root?.removeEventListener("animationcancel", onPaneAnimationComplete);
    };
    const bind = () => {
      structureChanged = false;
      unbindAnimations();
      root = document.querySelector<HTMLElement>(rootSelector) ?? undefined;
      structureObserver.disconnect();
      if (root) {
        structureObserver.observe(root, { childList: true, subtree: true });
        for (
          let parent = root.parentElement;
          parent;
          parent = parent.parentElement
        )
          structureObserver.observe(parent, { childList: true });
      } else {
        structureObserver.observe(document.body, {
          childList: true,
          subtree: true,
        });
      }
      panes = root
        ? Array.from(
            root.querySelectorAll<HTMLElement>("[data-workspace-leaf-id]"),
          ).filter((pane) => ids.includes(pane.dataset.workspaceLeafId ?? ""))
        : [];
      observer?.disconnect();
      if (slotRef.current) observer?.observe(slotRef.current);
      if (root) observer?.observe(root);
      panes.forEach((pane) => observer?.observe(pane));
      root?.addEventListener("animationend", onPaneAnimationComplete);
      root?.addEventListener("animationcancel", onPaneAnimationComplete);
    };
    const measure = () => {
      frame = 0;
      if (
        structureChanged ||
        (root !== undefined && !root.isConnected) ||
        panes.some((pane) => !pane.isConnected)
      )
        bind();
      const slot = slotRef.current;
      const sections =
        slot && root?.isConnected && panes.length === ids.length
          ? projectPaneTabGeometry(
              slot.getBoundingClientRect(),
              panes.map((pane) => {
                const { left, right, top, bottom } =
                  pane.getBoundingClientRect();
                return {
                  id: pane.dataset.workspaceLeafId ?? "",
                  left,
                  right,
                  top,
                  bottom,
                };
              }),
            )
          : null;
      const targets = Object.fromEntries(
        panes.flatMap((pane) => {
          const target = pane.querySelector<HTMLElement>(
            "[data-pane-tab-header]",
          );
          return target ? [[pane.dataset.workspaceLeafId ?? "", target]] : [];
        }),
      );
      setSnapshot((previous) =>
        previous?.source === source &&
        JSON.stringify(previous.sections) === JSON.stringify(sections) &&
        Object.keys(previous.targets).length === Object.keys(targets).length &&
        Object.entries(targets).every(
          ([id, target]) => previous.targets[id] === target,
        )
          ? previous
          : { source, sections, targets },
      );
    };
    const schedule = () => {
      if (!frame) frame = requestAnimationFrame(measure);
    };
    const structureObserver = new MutationObserver((records) => {
      if (
        records.some(({ addedNodes, removedNodes, target }) => {
          if (root && !root.isConnected) return true;
          const selector = root?.contains(target) ? paneSelector : rootSelector;
          for (const nodes of [addedNodes, removedNodes]) {
            for (const node of nodes) {
              if (
                node instanceof Element &&
                (node.matches(selector) || node.querySelector(selector))
              )
                return true;
            }
          }
          return false;
        })
      ) {
        structureChanged = true;
        schedule();
      }
    });
    frame = requestAnimationFrame(() => {
      frame = 0;
      observer = new ResizeObserver(schedule);
      measure();
    });
    window.addEventListener("resize", schedule);
    return () => {
      cancelAnimationFrame(frame);
      structureObserver.disconnect();
      observer?.disconnect();
      unbindAnimations();
      window.removeEventListener("resize", schedule);
    };
  }, [groupId, leafSignature, source]);
  return {
    slotRef,
    targets: snapshot?.source === source ? snapshot.targets : {},
    sections: snapshot?.source === source ? snapshot.sections : null,
  };
}
