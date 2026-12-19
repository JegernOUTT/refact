import { afterEach, describe, expect, it, vi } from "vitest";
import { setEventBusAccount } from "../../../services/refact/eventBus/account";
import {
  SUPERVISION_REQUEST_TTL_MS,
  consumeSupervisionRequest,
  openSupervision,
  peekSupervisionRequest,
  resetSupervisionRequests,
  subscribeSupervisionRequests,
  type SupervisionView,
} from "./supervisionNavigation";

afterEach(() => {
  resetSupervisionRequests();
  setEventBusAccount(null);
  vi.useRealTimers();
});

describe("supervision navigation", () => {
  it("is consumed exactly once", () => {
    const listener = vi.fn();
    const unsubscribe = subscribeSupervisionRequests(listener);
    openSupervision("causal", "  decision:d  ");
    expect(listener).toHaveBeenCalledTimes(1);
    const request = peekSupervisionRequest();
    expect(request).toMatchObject({ view: "causal", eventId: "decision:d" });
    if (!request) throw new Error("request missing");
    expect(consumeSupervisionRequest(request.id)).toEqual(request);
    expect(consumeSupervisionRequest(request.id)).toBeNull();
    expect(peekSupervisionRequest()).toBeNull();
    unsubscribe();
  });

  it("keeps only the newest request and drops an empty event id", () => {
    openSupervision("causal", "decision:d");
    const older = peekSupervisionRequest();
    openSupervision("attention", "   ");
    const newer = peekSupervisionRequest();
    expect(newer).toMatchObject({ view: "attention" });
    expect(newer).not.toHaveProperty("eventId");
    if (!older || !newer) throw new Error("request missing");
    expect(consumeSupervisionRequest(older.id)).toBeNull();
    expect(consumeSupervisionRequest(newer.id)).toEqual(newer);
  });

  it("expires when nothing mounts to take it", () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    const listener = vi.fn();
    const unsubscribe = subscribeSupervisionRequests(listener);
    openSupervision("attention");
    vi.advanceTimersByTime(SUPERVISION_REQUEST_TTL_MS - 1);
    expect(peekSupervisionRequest()).not.toBeNull();
    vi.advanceTimersByTime(1);
    expect(peekSupervisionRequest()).toBeNull();
    expect(listener).toHaveBeenCalledTimes(2);
    expect(vi.getTimerCount()).toBe(0);
    unsubscribe();
  });

  it("is never applied for a different signed-in account", () => {
    setEventBusAccount({ id: "alice", role: "admin" });
    openSupervision("attention", "q1");
    setEventBusAccount({ id: "bob", role: "admin" });
    expect(peekSupervisionRequest()).toBeNull();
  });

  it("rejects an unknown view instead of guessing one", () => {
    expect(() => openSupervision("hooks" as SupervisionView)).toThrow(
      TypeError,
    );
    expect(peekSupervisionRequest()).toBeNull();
  });
});
