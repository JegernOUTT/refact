const listeners = new Set<() => void>();
let release: (() => void) | undefined;

function notify() {
  for (const listener of Array.from(listeners)) listener();
}

function watchWrite(history: History, method: "pushState" | "replaceState") {
  const prior = Object.getOwnPropertyDescriptor(history, method);
  const original = history[method];
  let active = true;
  function write(this: History, ...args: Parameters<History["pushState"]>) {
    original.apply(this, args);
    if (active) notify();
  }
  history[method] = write;
  return () => {
    // A later wrapper may still delegate to this one after we unsubscribe.
    active = false;
    if (history[method] !== write) return;
    if (prior) Object.defineProperty(history, method, prior);
    else Reflect.deleteProperty(history, method);
  };
}

function watchLocation() {
  const target = window as Window & { navigation?: EventTarget };
  target.addEventListener("popstate", notify);
  target.addEventListener("hashchange", notify);
  const { navigation } = target;
  navigation?.addEventListener("currententrychange", notify);
  const restorePush = !navigation && watchWrite(target.history, "pushState");
  const restoreReplace =
    !navigation && watchWrite(target.history, "replaceState");
  return () => {
    if (restoreReplace) restoreReplace();
    if (restorePush) restorePush();
    navigation?.removeEventListener("currententrychange", notify);
    target.removeEventListener("hashchange", notify);
    target.removeEventListener("popstate", notify);
  };
}

export function subscribeToLocation(onChange: () => void) {
  const listener = () => onChange();
  listeners.add(listener);
  release ??= watchLocation();
  return () => {
    if (!listeners.delete(listener) || listeners.size !== 0) return;
    release?.();
    release = undefined;
  };
}

export function readPath() {
  return window.location.pathname;
}

export function readHash() {
  return window.location.hash;
}
