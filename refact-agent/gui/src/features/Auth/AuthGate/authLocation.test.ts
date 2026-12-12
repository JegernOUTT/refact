import { afterEach, describe, expect, it, vi } from "vitest";
import { subscribeToLocation } from "./authLocation";

const initialHref = window.location.href;
const subscriptions: (() => void)[] = [];
function subscribe(fn: () => void) {
  const unsubscribe = subscribeToLocation(fn);
  subscriptions.push(unsubscribe);
  return unsubscribe;
}

afterEach(() => {
  for (const unsubscribe of subscriptions.splice(0)) unsubscribe();
  vi.unstubAllGlobals();
  window.history.replaceState(null, "", initialHref);
});

describe("auth location lifetime", () => {
  it("restores inherited methods after the last listener, even across resubscribe", () => {
    const onChange = vi.fn();
    const first = subscribe(onChange);
    const second = subscribe(onChange);
    first();
    window.history.pushState(null, "", "/p/atlas/");
    expect(onChange).toHaveBeenCalledTimes(1);
    second();
    for (const method of ["pushState", "replaceState"]) {
      expect(
        Object.getOwnPropertyDescriptor(window.history, method),
      ).toBeUndefined();
    }
    const third = subscribe(onChange);
    second();
    window.history.replaceState(null, "", "/p/beacon/");
    expect(onChange).toHaveBeenCalledTimes(2);
    third();
    window.history.pushState(null, "", "/");
    window.dispatchEvent(new Event("hashchange"));
    window.dispatchEvent(new Event("popstate"));
    expect(onChange).toHaveBeenCalledTimes(2);
  });

  it.each(["pushState", "replaceState"] as const)(
    "leaves later %s wrappers in place without double delivery on resubscribe",
    (method) => {
      const onChange = vi.fn();
      const stop = subscribe(onChange);
      const delegate = window.history[method].bind(window.history);
      const foreign = vi.fn(delegate);
      Object.defineProperty(window.history, method, {
        configurable: true,
        writable: true,
        value: foreign,
      });
      try {
        stop();
        expect(
          Object.getOwnPropertyDescriptor(window.history, method)?.value,
        ).toBe(foreign);
        const stopAgain = subscribe(onChange);
        window.history[method](null, "", "/p/atlas/");
        expect(onChange).toHaveBeenCalledTimes(1);
        expect(foreign).toHaveBeenCalledOnce();
        expect(window.location.pathname).toBe("/p/atlas/");
        stopAgain();
        expect(
          Object.getOwnPropertyDescriptor(window.history, method)?.value,
        ).toBe(foreign);
        const last = subscribe(onChange);
        window.history[method](null, "", "/p/beacon/");
        expect(onChange).toHaveBeenCalledTimes(2);
        last();
      } finally {
        Reflect.deleteProperty(window.history, method);
      }
    },
  );

  it("releases the native navigation source when a new source takes its place", () => {
    const previous = new EventTarget();
    vi.stubGlobal("navigation", previous);
    const first = subscribe(vi.fn());
    first();
    const current = new EventTarget();
    vi.stubGlobal("navigation", current);
    const onChange = vi.fn();
    subscribe(onChange);
    previous.dispatchEvent(new Event("currententrychange"));
    expect(onChange).not.toHaveBeenCalled();
    current.dispatchEvent(new Event("currententrychange"));
    expect(onChange).toHaveBeenCalledOnce();
  });
});
