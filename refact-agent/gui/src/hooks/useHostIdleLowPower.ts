import { useEffect, useSyncExternalStore } from "react";

export const HOST_IDLE_LOW_POWER_MS = 30_000;

const ACTIVITY_EVENTS = [
  "pointerdown",
  "pointermove",
  "keydown",
  "wheel",
  "focusin",
  "touchstart",
] as const;

let lowPower = false;
const listeners = new Set<() => void>();

function setLowPower(next: boolean) {
  if (next === lowPower) return;
  lowPower = next;
  if (next) document.documentElement.dataset.lowPower = "on";
  else delete document.documentElement.dataset.lowPower;
  listeners.forEach((listener) => {
    listener();
  });
}

function subscribe(listener: () => void) {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function useHostLowPower(): boolean {
  return useSyncExternalStore(
    subscribe,
    () => lowPower,
    () => false,
  );
}

export function isJetBrainsHost(): boolean {
  return typeof window.postIntellijMessage === "function";
}

export function watchHostIdle(
  isEligible: () => boolean = isJetBrainsHost,
  idleMs: number = HOST_IDLE_LOW_POWER_MS,
): () => void {
  let lastActivityAt = Date.now();
  let timer: ReturnType<typeof setTimeout> | undefined;
  const schedule = (delayMs: number) => {
    timer = setTimeout(check, delayMs);
  };
  const check = () => {
    const remainingMs = lastActivityAt + idleMs - Date.now();
    if (remainingMs > 0) {
      schedule(remainingMs);
      return;
    }
    timer = undefined;
    setLowPower(isEligible());
  };
  const onActivity = () => {
    lastActivityAt = Date.now();
    setLowPower(false);
    if (timer === undefined) schedule(idleMs);
  };
  ACTIVITY_EVENTS.forEach((type) => {
    window.addEventListener(type, onActivity, { capture: true, passive: true });
  });
  schedule(idleMs);
  return () => {
    clearTimeout(timer);
    ACTIVITY_EVENTS.forEach((type) => {
      window.removeEventListener(type, onActivity, { capture: true });
    });
    setLowPower(false);
  };
}

export function useHostIdleLowPower(): void {
  useEffect(() => watchHostIdle(), []);
}
