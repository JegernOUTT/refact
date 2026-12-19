import { afterEach, describe, expect, it, vi } from "vitest";
import {
  APP_MAX_SUBSCRIPTIONS,
  APP_SUBSCRIPTION_MAX_ERRORS,
  AppSubscriptions,
  appCapabilityFailure,
  clampSubscriptionInterval,
  parseAppPresentation,
  parseAppRecipeProposal,
} from "./appCapabilities";
import { AppBridgeError, type AppSubscriptionUpdate } from "./appSdk";

afterEach(() => vi.useRealTimers());

describe("appCapabilityFailure", () => {
  it("maps host statuses to frame codes with a bounded, single-line detail", () => {
    expect(
      appCapabilityFailure({
        status: 403,
        data: { detail: "dataset builds is not approved" },
      }),
    ).toMatchObject({
      code: "denied",
      message: "dataset builds is not approved",
    });
    expect(appCapabilityFailure({ status: 401, data: null })).toMatchObject({
      code: "denied",
      message: "The host denied this request",
    });
    expect(appCapabilityFailure({ status: 404, data: "gone" })).toMatchObject({
      code: "not_found",
      message: "gone",
    });
    expect(appCapabilityFailure({ status: 409, data: {} }).code).toBe(
      "conflict",
    );
    expect(appCapabilityFailure({ status: 422, data: {} }).code).toBe(
      "invalid_request",
    );
    expect(appCapabilityFailure({ status: 413, data: {} }).code).toBe(
      "too_large",
    );
    expect(
      appCapabilityFailure({ status: "FETCH_ERROR", error: "offline" }).code,
    ).toBe("unavailable");
    expect(appCapabilityFailure(new Error("boom")).code).toBe("failed");
    const long = appCapabilityFailure({
      status: 500,
      data: { error: `line\nbreak\u0000${"x".repeat(500)}` },
    });
    expect(long.code).toBe("failed");
    expect(long.message.length).toBeLessThanOrEqual(200);
    expect(long.message).toBe(`line break ${"x".repeat(188)}…`);
    expect(
      appCapabilityFailure({
        status: 400,
        data: { error: "resource not granted", code: "denied" },
      }),
    ).toMatchObject({ code: "denied", message: "resource not granted" });
    expect(
      appCapabilityFailure({
        status: 400,
        data: { error: "bad filter", code: "root" },
      }),
    ).toMatchObject({ code: "invalid_request", message: "bad filter" });
    const own = new AppBridgeError("view_replaced", "replaced");
    expect(appCapabilityFailure(own)).toBe(own);
  });
});

describe("parseAppRecipeProposal", () => {
  it("accepts only well-formed proposals", () => {
    expect(
      parseAppRecipeProposal({
        kind: "recipe_request",
        recipe_id: "nightly-build",
        arguments: { branch: "main" },
        extra: true,
      }),
    ).toEqual({
      kind: "recipe_request",
      recipe_id: "nightly-build",
      arguments: { branch: "main" },
    });
    expect(
      parseAppRecipeProposal({ kind: "recipe_request", recipe_id: "r1" }),
    ).toEqual({ kind: "recipe_request", recipe_id: "r1", arguments: {} });
    for (const value of [
      { kind: "recipe_request", recipe_id: "bad id" },
      { kind: "recipe_request", recipe_id: "r", arguments: [1] },
      { kind: "recipe_run", recipe_id: "r" },
      { rows: [] },
      null,
    ])
      expect(parseAppRecipeProposal(value)).toBeNull();
  });
});

describe("parseAppPresentation", () => {
  it("keeps only the presentation fields and validates them", () => {
    expect(
      parseAppPresentation({
        view: "timeline",
        selection: { ids: [1, 2] },
        filters: { status: "failed" },
        annotation: "Look at the spike",
        view_token: "never forwarded",
      }),
    ).toEqual({
      view: "timeline",
      selection: { ids: [1, 2] },
      filters: { status: "failed" },
      annotation: "Look at the spike",
    });
    expect(parseAppPresentation({ selection: null })).toEqual({
      selection: null,
    });
    for (const value of [
      {},
      { other: 1 },
      { view: "has space" },
      { filters: ["a"] },
      { annotation: "x".repeat(4001) },
      { selection: "x".repeat(70_000) },
      "timeline",
    ])
      expect(parseAppPresentation(value)).toBeNull();
  });
});

describe("clampSubscriptionInterval", () => {
  it("bounds polling between two seconds and five minutes", () => {
    expect(clampSubscriptionInterval(undefined)).toBe(10_000);
    expect(clampSubscriptionInterval(Number.NaN)).toBe(10_000);
    expect(clampSubscriptionInterval(1)).toBe(2_000);
    expect(clampSubscriptionInterval(1e12)).toBe(300_000);
    expect(clampSubscriptionInterval(4_500.7)).toBe(4_500);
  });
});

describe("AppSubscriptions", () => {
  type Identity = { token: string };
  function setup() {
    const first: Identity = { token: "secret-1" };
    const host = {
      current: first as Identity | null,
      visible: true,
      replies: [] as (() => unknown)[],
      fetched: [] as { token: string; resource: string; options: unknown }[],
      delivered: [] as { id: string; update: AppSubscriptionUpdate }[],
    };
    const subs = new AppSubscriptions<Identity>({
      identity: () => host.current,
      visible: () => host.visible,
      fetch: (identity, resource, options) => {
        host.fetched.push({ token: identity.token, resource, options });
        const next = host.replies.shift();
        if (!next) return Promise.reject(new Error("unexpected fetch"));
        try {
          return Promise.resolve(next());
        } catch (error) {
          return Promise.reject(error);
        }
      },
      deliver: (id, update) => host.delivered.push({ id, update }),
    });
    return { subs, host, first };
  }
  const reply = (value: unknown) => () => value;
  const reject = (error: unknown) => () => {
    throw error;
  };

  it("opens with a snapshot, polls at the interval and delivers only changes", async () => {
    vi.useFakeTimers();
    const { subs, host } = setup();
    host.replies.push(reply({ n: 1 }));
    await expect(
      subs.open("git.status", { path: "src" }, 2_000),
    ).resolves.toEqual({ subscription: "s1", data: { n: 1 } });
    expect(host.fetched).toEqual([
      { token: "secret-1", resource: "git.status", options: { path: "src" } },
    ]);
    host.replies.push(reply({ n: 1 }), reply({ n: 2 }));
    await vi.advanceTimersByTimeAsync(1_999);
    expect(host.fetched).toHaveLength(1);
    await vi.advanceTimersByTimeAsync(1);
    expect(host.fetched).toHaveLength(2);
    expect(host.delivered).toEqual([]);
    await vi.advanceTimersByTimeAsync(2_000);
    expect(host.delivered).toEqual([
      { id: "s1", update: { type: "data", data: { n: 2 } } },
    ]);
    expect(subs.close("s1")).toBe(true);
    expect(subs.close("s1")).toBe(false);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(host.fetched).toHaveLength(3);
  });

  it("ignores generated timestamps, but ends both aliases immediately on revoke", async () => {
    vi.useFakeTimers();
    const { host, subs } = setup();
    const snapshot = {
      schema_version: 1,
      resource: "goal",
      generated_at_ms: 1,
      data: { revision: 3 },
    };
    host.replies.push(
      reply(snapshot),
      reply(snapshot),
      reply({ ...snapshot, generated_at_ms: 2 }),
      reply({ ...snapshot, generated_at_ms: 3 }),
    );
    await subs.open("goal", {}, 2000);
    await subs.open("refact.goal", {}, 2000);
    await vi.advanceTimersByTimeAsync(2000);
    expect(host.delivered).toEqual([]);
    subs.revoke("goal");
    expect(host.delivered.map(({ update }) => update.type)).toEqual([
      "end",
      "end",
    ]);
    expect(subs.size).toBe(0);
    await vi.advanceTimersByTimeAsync(2000);
    expect(host.fetched).toHaveLength(4);
  });

  it("pauses without fetching while hidden or while the lease is suspended", async () => {
    vi.useFakeTimers();
    const { subs, host, first } = setup();
    host.replies.push(reply(1));
    await subs.open("r", {}, 2_000);
    host.visible = false;
    await vi.advanceTimersByTimeAsync(10_000);
    host.visible = true;
    host.current = null;
    await vi.advanceTimersByTimeAsync(10_000);
    expect(host.fetched).toHaveLength(1);
    host.current = first;
    host.replies.push(reply(2));
    await vi.advanceTimersByTimeAsync(2_000);
    expect(host.fetched).toHaveLength(2);
    expect(host.delivered).toEqual([
      { id: "s1", update: { type: "data", data: 2 } },
    ]);
  });

  it("ends on view replacement and drops results fetched under the old view", async () => {
    vi.useFakeTimers();
    const { subs, host } = setup();
    host.replies.push(reply("a"), reply("b"));
    await subs.open("one", {}, 2_000);
    await subs.open("two", {}, 5_000);
    let release: (value: unknown) => void = () => undefined;
    host.replies.push(() => new Promise((resolve) => (release = resolve)));
    await vi.advanceTimersByTimeAsync(2_000);
    expect(host.fetched).toHaveLength(3);
    host.current = { token: "secret-2" };
    release("stale secret data");
    await vi.advanceTimersByTimeAsync(0);
    expect(host.delivered).toEqual([
      {
        id: "s1",
        update: {
          type: "end",
          error: {
            code: "view_replaced",
            message: "The app view was replaced",
          },
        },
      },
    ]);
    await vi.advanceTimersByTimeAsync(5_000);
    expect(host.fetched.map((f) => f.token)).toEqual([
      "secret-1",
      "secret-1",
      "secret-1",
    ]);
    expect(host.delivered.map((d) => [d.id, d.update.type])).toEqual([
      ["s1", "end"],
      ["s2", "end"],
    ]);
    expect(JSON.stringify(host.delivered)).not.toContain("stale");
    expect(subs.size).toBe(0);
  });

  it("ends on denial and after repeated transient failures", async () => {
    vi.useFakeTimers();
    const { subs, host } = setup();
    host.replies.push(reply(1), reply(1));
    await subs.open("denied", {}, 2_000);
    await subs.open("flaky", {}, 3_000);
    host.replies.push(
      reject({ status: 403, data: { detail: "resource revoked" } }),
    );
    await vi.advanceTimersByTimeAsync(2_000);
    expect(host.delivered).toEqual([
      {
        id: "s1",
        update: {
          type: "end",
          error: { code: "denied", message: "resource revoked" },
        },
      },
    ]);
    for (let i = 0; i < APP_SUBSCRIPTION_MAX_ERRORS; i++)
      host.replies.push(reject({ status: 503, data: { detail: "busy" } }));
    await vi.advanceTimersByTimeAsync(3_000 * APP_SUBSCRIPTION_MAX_ERRORS);
    expect(host.delivered.slice(1).map((d) => d.update)).toEqual([
      { type: "error", error: { code: "failed", message: "busy" } },
      { type: "error", error: { code: "failed", message: "busy" } },
      { type: "end", error: { code: "failed", message: "busy" } },
    ]);
    expect(subs.size).toBe(0);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(host.fetched).toHaveLength(2 + 1 + APP_SUBSCRIPTION_MAX_ERRORS);
  });

  it("bounds open subscriptions and releases slots on failure and close", async () => {
    const { subs, host } = setup();
    host.replies.push(reject({ status: 404, data: { detail: "no such" } }));
    await expect(subs.open("missing", {})).rejects.toMatchObject({
      code: "not_found",
      message: "no such",
    });
    expect(subs.size).toBe(0);
    for (let i = 0; i < APP_MAX_SUBSCRIPTIONS; i++) {
      host.replies.push(reply(i));
      await subs.open(`r${i}`, {});
    }
    await expect(subs.open("extra", {})).rejects.toMatchObject({
      code: "busy",
    });
    subs.close("s2");
    host.replies.push(reply("ok"));
    await expect(subs.open("extra", {})).resolves.toMatchObject({
      data: "ok",
    });
    subs.dispose();
    expect(subs.size).toBe(0);
  });

  it("refuses to open without a live identity and ends everything on dispose", async () => {
    vi.useFakeTimers();
    const { subs, host } = setup();
    host.current = null;
    await expect(subs.open("r", {})).rejects.toMatchObject({
      code: "unavailable",
    });
    expect(host.fetched).toEqual([]);
    host.current = { token: "secret-1" };
    let release: (value: unknown) => void = () => undefined;
    host.replies.push(() => new Promise((resolve) => (release = resolve)));
    const opening = subs.open("slow", {});
    host.current = { token: "secret-2" };
    release("old data");
    await expect(opening).rejects.toMatchObject({ code: "view_replaced" });
    host.replies.push(reply(1));
    await expect(subs.open("r", {}, 2_000)).resolves.toMatchObject({
      subscription: "s2",
    });
    subs.dispose();
    expect(host.delivered).toEqual([
      {
        id: "s2",
        update: {
          type: "end",
          error: { code: "unavailable", message: "App view closed" },
        },
      },
    ]);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(host.fetched).toHaveLength(2);
    await expect(subs.open("r", {})).rejects.toMatchObject({
      code: "unavailable",
    });
  });
});
