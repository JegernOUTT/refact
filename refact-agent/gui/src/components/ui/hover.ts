export function onHoverInterrupt(dismiss: () => void) {
  window.addEventListener("blur", dismiss);
  document.addEventListener("visibilitychange", dismiss);
  document.addEventListener("pointercancel", dismiss, true);
  return () => {
    window.removeEventListener("blur", dismiss);
    document.removeEventListener("visibilitychange", dismiss);
    document.removeEventListener("pointercancel", dismiss, true);
  };
}

export function crossingHoverGap(
  event: Pick<MouseEvent, "clientX" | "clientY">,
  trigger: Element | null,
  popup: Element | null,
) {
  if (!trigger || !popup) return false;
  const a = trigger.getBoundingClientRect();
  const b = popup.getBoundingClientRect();
  return (
    event.clientX >= Math.min(a.left, b.left) &&
    event.clientX <= Math.max(a.right, b.right) &&
    event.clientY >= Math.min(a.top, b.top) &&
    event.clientY <= Math.max(a.bottom, b.bottom)
  );
}
