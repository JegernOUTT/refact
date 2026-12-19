import { afterEach, describe, expect, it, vi } from "vitest";
import {
  APP_MAX_AGENT_REQUEST_CHARS,
  APP_MAX_CAPABILITY_CHARS,
  AppBridgeHost,
  appSdkRuntime,
  createAppChannel,
  makeAppEnvelope,
  parseAppMessage,
  sanitizeChildRequest,
  type AppEnvelope,
} from "./appSdk";
import { buildAppDocument } from "./appDocument";

const binding = { channel: "abcdef0123456789", generation: 3 };

function env(fields: Partial<AppEnvelope>): Record<string, unknown> {
  return { ...makeAppEnvelope(binding, { kind: "request" }), ...fields };
}

describe("parseAppMessage", () => {
  it("accepts a valid request", () => {
    const e = parseAppMessage(
      env({ id: "c1", method: "ready", params: {} }),
      binding,
    );
    expect(e?.method).toBe("ready");
  });
  it("rejects stale channel, generation, type and bad ids", () => {
    expect(
      parseAppMessage(
        env({ id: "c1", method: "ready", channel: "x" }),
        binding,
      ),
    ).toBeNull();
    expect(
      parseAppMessage(
        env({ id: "c1", method: "ready", generation: 2 }),
        binding,
      ),
    ).toBeNull();
    expect(
      parseAppMessage(
        { ...env({ id: "c1", method: "ready" }), type: "other" },
        binding,
      ),
    ).toBeNull();
    expect(
      parseAppMessage(env({ id: "x1", method: "ready" }), binding),
    ).toBeNull();
    expect(
      parseAppMessage(env({ kind: "response", id: "h1" }), binding),
    ).toBeNull();
    expect(parseAppMessage("str", binding)).toBeNull();
  });
});

describe("sanitizeChildRequest", () => {
  it("strips unknown params so child cannot self-grant host ids", () => {
    const e = parseAppMessage(
      env({
        id: "c2",
        method: "context.stage",
        params: { text: "hi", chatId: "evil", viewId: "v" },
      }),
      binding,
    );
    expect(e && sanitizeChildRequest(e)).toEqual({
      kind: "request",
      id: "c2",
      method: "context.stage",
      params: { text: "hi" },
    });
  });
  it("rejects unknown methods and host-prefixed ids", () => {
    const a = parseAppMessage(env({ id: "c3", method: "host.exec" }), binding);
    expect(a && sanitizeChildRequest(a)).toBeNull();
    const b = parseAppMessage(env({ id: "h3", method: "ready" }), binding);
    expect(b && sanitizeChildRequest(b)).toBeNull();
    const c = parseAppMessage(
      env({ id: "c4", method: "event.emit", params: { name: "bad name" } }),
      binding,
    );
    expect(c && sanitizeChildRequest(c)).toBeNull();
  });
});

describe("AppBridgeHost", () => {
  afterEach(() => vi.useRealTimers());

  function setup(handlers = {}) {
    const posted: unknown[] = [];
    const contentWindow = {
      postMessage: (m: unknown) => posted.push(m),
    } as unknown as Window;
    const frame = { contentWindow } as HTMLIFrameElement;
    const target = new EventTarget() as unknown as Window;
    const rejected: string[] = [];
    const host = new AppBridgeHost({
      ...binding,
      getFrame: () => frame,
      handlers: {
        ready: () => ({ appearance: "light", state: null }),
        ...handlers,
      },
      onRejected: (r) => rejected.push(r),
    });
    host.attach(target);
    const send = (
      data: unknown,
      source: unknown = contentWindow,
      origin = "null",
    ) =>
      target.dispatchEvent(
        new MessageEvent("message", { data, source: source as Window, origin }),
      );
    return { host, posted, send, rejected, contentWindow };
  }
  const flush = () => new Promise((r) => setTimeout(r, 0));

  it("ignores foreign sources and non-null origins", async () => {
    const { send, posted, rejected } = setup();
    send(env({ id: "c1", method: "ready" }), {});
    send(env({ id: "c1", method: "ready" }), undefined, "https://evil");
    await flush();
    expect(posted).toEqual([]);
    expect(rejected).toEqual(["origin"]);
  });

  it("gates methods until ready and dedupes ids", async () => {
    const stage = vi.fn(() => "ok");
    const { send, posted, rejected, host } = setup({ "context.stage": stage });
    send(env({ id: "c1", method: "context.stage", params: { text: "a" } }));
    await flush();
    expect((posted[0] as AppEnvelope).error?.code).toBe("not_ready");
    send(env({ id: "c2", method: "ready", params: {} }));
    await flush();
    expect(host.isReady).toBe(true);
    send(env({ id: "c3", method: "context.stage", params: { text: "a" } }));
    send(env({ id: "c3", method: "context.stage", params: { text: "a" } }));
    await flush();
    expect(stage).toHaveBeenCalledTimes(1);
    expect(rejected).toContain("duplicate_id");
  });

  it("drops late handler results after detach", async () => {
    let release: (v: unknown) => void = () => undefined;
    const { send, posted, host } = setup({
      "state.get": () => new Promise((r) => (release = r)),
    });
    send(env({ id: "c1", method: "ready" }));
    await flush();
    send(env({ id: "c2", method: "state.get" }));
    await flush();
    host.detach();
    release({ state: 1 });
    await flush();
    expect(posted.filter((m) => (m as AppEnvelope).id === "c2")).toEqual([]);
  });

  it("correlates host requests by id and rejects unknown responses", async () => {
    const { send, posted, host, rejected } = setup();
    await expect(host.request("capture", {})).rejects.toMatchObject({
      code: "not_ready",
    });
    send(env({ id: "c1", method: "ready" }));
    await flush();
    const p = host.request("capture", {});
    const req = posted.at(-1) as AppEnvelope;
    expect(req.id).toMatch(/^h\d+$/);
    send(env({ kind: "response", id: "h999", ok: true, result: 1 }));
    send(
      env({
        kind: "response",
        id: req.id,
        ok: true,
        result: { status: "error" },
      }),
    );
    await expect(p).resolves.toEqual({ status: "error" });
    expect(rejected).toContain("unknown_response");
  });

  it("times out host requests", async () => {
    const { send, host } = setup();
    send(env({ id: "c1", method: "ready" }));
    await flush();
    vi.useFakeTimers();
    const p = host.request("capture", {}, 50);
    vi.advanceTimersByTime(60);
    await expect(p).rejects.toMatchObject({ code: "timeout" });
  });

  it("creates distinct channels", () => {
    expect(createAppChannel()).not.toBe(createAppChannel());
    expect(createAppChannel()).toMatch(/^[0-9a-f]{32}$/);
  });

  it("delivers state, event and action requests above the former 1M char cap exactly", async () => {
    const big = "ä".repeat(1_200_000) + "z".repeat(300_000);
    const setState = vi.fn((params: unknown) => ({
      state: (params as { state: unknown }).state,
      revision: 1,
    }));
    const emit = vi.fn(() => "emitted");
    const action = vi.fn(() => "requested");
    const { send, posted, rejected } = setup({
      "state.set": setState,
      "event.emit": emit,
      "action.request": action,
    });
    send(env({ id: "c1", method: "ready", params: {} }));
    await flush();
    const state = { doc: big, rows: [big.slice(0, 10)] };
    send(env({ id: "c2", method: "state.set", params: { state } }));
    send(
      env({
        id: "c3",
        method: "event.emit",
        params: { name: "big.event", payload: { blob: big } },
      }),
    );
    send(
      env({
        id: "c4",
        method: "action.request",
        params: { name: "big.action", payload: [big] },
      }),
    );
    await flush();
    expect(rejected).toEqual([]);
    expect(setState).toHaveBeenCalledTimes(1);
    expect(setState.mock.calls[0][0]).toEqual({ state });
    expect(emit.mock.calls[0]).toEqual([
      { name: "big.event", payload: { blob: big } },
      expect.anything(),
    ]);
    expect(action.mock.calls[0]).toEqual([
      { name: "big.action", payload: [big] },
      expect.anything(),
    ]);
    const responses = posted as AppEnvelope[];
    expect(responses.find((m) => m.id === "c2")).toMatchObject({
      ok: true,
      result: { state, revision: 1 },
    });
    expect(responses.find((m) => m.id === "c3")?.result).toBe("emitted");
    expect(responses.find((m) => m.id === "c4")?.result).toBe("requested");
  });

  it("keeps context and capture response limits", async () => {
    const stage = vi.fn(() => "ok");
    const { send, posted, rejected, host } = setup({ "context.stage": stage });
    send(env({ id: "c1", method: "ready", params: {} }));
    await flush();
    send(
      env({
        id: "c2",
        method: "context.stage",
        params: { text: "x".repeat(200_001) },
      }),
    );
    await flush();
    expect(stage).not.toHaveBeenCalled();
    expect(
      (posted as AppEnvelope[]).find((m) => m.id === "c2")?.error?.code,
    ).toBe("invalid_request");
    const pending = host.request("capture", {}, 50);
    const req = posted.at(-1) as AppEnvelope;
    send(
      env({
        kind: "response",
        id: req.id,
        ok: true,
        result: "x".repeat(12_000_001),
      }),
    );
    expect(rejected).toContain("size");
    await expect(pending).rejects.toMatchObject({ code: "timeout" });
  });
});

describe("appSdkRuntime theme tokens", () => {
  it("updates CSS variables in place and rejects unsafe values", async () => {
    const channel = "abcdef0123456789";
    const doc = buildAppDocument({
      channel,
      generation: 1,
      appearance: "dark",
      html: '<input id="draft" value="typed">',
      themeTokens: { "--rf-bg": "#0c0d0f" },
    });
    const frame = document.createElement("iframe");
    document.body.appendChild(frame);
    const win = frame.contentWindow;
    if (!win) throw new Error("no frame window");
    const posted = vi.spyOn(win.parent, "postMessage");
    win.document.open();
    win.document.write(doc);
    win.document.close();
    await new Promise((r) => setTimeout(r, 0));
    const draft = win.document.getElementById("draft") as HTMLInputElement;
    draft.value = "local edit";
    const style = win.document.getElementById("refact-app-theme-tokens");
    const sheet = (style as HTMLStyleElement | null)?.sheet;
    const rule = sheet?.cssRules[0] as CSSStyleRule | undefined;
    if (!rule) throw new Error("token rule missing");
    win.dispatchEvent(
      new MessageEvent("message", {
        source: win.parent,
        data: {
          type: "refact-app",
          v: 1,
          channel,
          generation: 1,
          kind: "notification",
          method: "theme",
          params: {
            appearance: "light",
            tokens: {
              "--rf-bg": "#fcfcfd",
              "--rf-color-accent": "#006adc",
              "--rf-border-strong": "#808080",
              "--rf-space-2": "8px",
              "--rf-color-fg": "red;}body{display:none",
              "--rf-color-muted": "url(x)",
            },
          },
        },
      }),
    );
    expect(rule.style.getPropertyValue("--rf-bg").trim()).toBe("#fcfcfd");
    expect(rule.style.getPropertyValue("--rf-color-accent").trim()).toBe(
      "#006adc",
    );
    expect(rule.style.getPropertyValue("--rf-border-strong").trim()).toBe(
      "#808080",
    );
    expect(rule.style.getPropertyValue("--rf-space-2").trim()).toBe("8px");
    expect(
      win.document.getElementById("refact-app-theme-base")?.textContent,
    ).toContain(
      "scrollbar-color:var(--rf-app-scrollbar-thumb) var(--rf-app-scrollbar-track)",
    );
    expect(rule.style.getPropertyValue("--rf-color-fg")).toBe("");
    expect(rule.style.getPropertyValue("--rf-color-muted")).toBe("");
    expect(
      win.document.documentElement.getAttribute("data-refact-appearance"),
    ).toBe("light");
    win.dispatchEvent(
      new MessageEvent("message", {
        source: win.parent,
        data: {
          type: "refact-app",
          v: 1,
          channel,
          generation: 1,
          kind: "notification",
          method: "theme",
          params: { appearance: "dark", tokens: { "--rf-bg": "#0c0d0f" } },
        },
      }),
    );
    expect(rule.style.getPropertyValue("--rf-bg").trim()).toBe("#0c0d0f");
    expect(rule.style.getPropertyValue("--rf-color-accent")).toBe("");
    expect(win.document.getElementById("draft")).toBe(draft);
    expect(draft.value).toBe("local edit");
    type Sdk = {
      ready: () => Promise<unknown>;
      getState: () => Promise<unknown>;
      setState: (state: unknown) => Promise<unknown>;
      readonly state: unknown;
      on: (name: string, listener: (payload: unknown) => void) => void;
    };
    const sdk = (win as unknown as { refactApp: Sdk }).refactApp;
    const stateChanged = vi.fn((payload: unknown) => {
      draft.value = String(
        (payload as { state: { count: number } }).state.count,
      );
    });
    sdk.on("state", stateChanged);
    const send = (fields: Record<string, unknown>) =>
      win.dispatchEvent(
        new MessageEvent("message", {
          source: win.parent,
          data: { type: "refact-app", v: 1, channel, generation: 1, ...fields },
        }),
      );
    const latestRequest = (method: string) => {
      const request = posted.mock.calls
        .map(([data]) => data as unknown)
        .reverse()
        .find(
          (data) =>
            typeof data === "object" &&
            data !== null &&
            (data as AppEnvelope).method === method,
        ) as AppEnvelope | undefined;
      if (!request) throw new Error(`missing ${method}`);
      return request.id;
    };
    send({
      kind: "notification",
      method: "state",
      params: { state: { count: 2 }, revision: 2 },
    });
    draft.value = "unsaved draft";
    send({
      kind: "notification",
      method: "state",
      params: { state: { count: 2 }, revision: 2 },
    });
    expect(draft.value).toBe("unsaved draft");
    expect(stateChanged).toHaveBeenCalledTimes(1);
    send({
      kind: "response",
      id: "c1",
      ok: true,
      result: { state: { count: 0 }, revision: 0 },
    });
    await sdk.ready();
    expect(sdk.state).toEqual({ count: 2 });
    const get = sdk.getState();
    const set = sdk.setState({ count: 3 });
    await new Promise((resolve) => setTimeout(resolve, 0));
    send({
      kind: "notification",
      method: "state",
      params: { state: { count: 4 }, revision: 4 },
    });
    send({
      kind: "response",
      id: latestRequest("state.set"),
      ok: true,
      result: { state: { count: 3 }, revision: 3 },
    });
    await expect(set).resolves.toEqual({ state: { count: 3 }, revision: 3 });
    send({
      kind: "response",
      id: latestRequest("state.get"),
      ok: true,
      result: { state: { count: 1 }, revision: 4 },
    });
    await expect(get).resolves.toEqual({ count: 4 });
    expect(sdk.state).toEqual({ count: 4 });
    expect(draft.value).toBe("4");
    expect(stateChanged).toHaveBeenCalledTimes(2);
    frame.remove();
    posted.mockRestore();
  });
});

describe("sanitizeChildRequest broker methods", () => {
  const parse = (method: string, params: unknown) => {
    const e = parseAppMessage(env({ id: "c9", method, params }), binding);
    return e && sanitizeChildRequest(e);
  };

  it("normalizes capability requests and never takes credentials from the frame", () => {
    expect(
      parse("capability", {
        op: "query",
        params: { dataset: "builds", limit: 2 },
        view_token: "forged",
        app_id: "other",
        expected_revision: "old",
      }),
    ).toEqual({
      kind: "request",
      id: "c9",
      method: "capability",
      params: { op: "query", params: { dataset: "builds", limit: 2 } },
    });
    expect(
      parse("capability", {
        op: "call",
        params: { tool: "search", arguments: { q: 1 }, view_token: "forged" },
      }),
    ).toMatchObject({
      params: {
        op: "call",
        params: { tool: "search", arguments: { q: 1 } },
      },
    });
    expect(
      parse("capability", { op: "call", params: { tool: "search" } }),
    ).toMatchObject({ params: { params: { tool: "search", arguments: {} } } });
    expect(
      parse("capability", { op: "describe", params: { anything: 1 } }),
    ).toMatchObject({ params: { op: "describe", params: {} } });
    expect(
      parse("capability", {
        op: "resource",
        params: { resource: "workspace.files:src/app", depth: 1 },
      }),
    ).toMatchObject({
      params: {
        op: "resource",
        params: { resource: "workspace.files:src/app", depth: 1 },
      },
    });
    for (const params of [
      { op: "exec", params: {} },
      { op: "query", params: {} },
      { op: "upsert", params: { dataset: "bad name" } },
      { op: "delete", params: [] },
      { op: "call", params: { arguments: {} } },
      { op: "call", params: { tool: "t", arguments: [1] } },
      { op: "resource", params: { resource: "has space" } },
      { op: "query", params: { dataset: "d", n: BigInt(1) } },
      {
        op: "upsert",
        params: { dataset: "d", rows: ["x".repeat(APP_MAX_CAPABILITY_CHARS)] },
      },
    ])
      expect(parse("capability", params)).toBeNull();
  });

  it("validates subscriptions and agent requests", () => {
    expect(
      parse("subscribe", {
        resource: "git.status",
        options: { path: "src" },
        intervalMs: 3000,
        extra: 1,
      }),
    ).toEqual({
      kind: "request",
      id: "c9",
      method: "subscribe",
      params: {
        resource: "git.status",
        options: { path: "src" },
        intervalMs: 3000,
      },
    });
    expect(parse("subscribe", { resource: "git.status" })).toMatchObject({
      params: { resource: "git.status", options: {} },
    });
    expect(parse("subscribe", { resource: "r", intervalMs: "1" })).toBeNull();
    expect(parse("subscribe", { resource: "bad resource" })).toBeNull();
    expect(parse("unsubscribe", { subscription: "s12" })).toMatchObject({
      params: { subscription: "s12" },
    });
    expect(parse("unsubscribe", { subscription: "x1" })).toBeNull();
    expect(
      parse("agent.request", {
        prompt: "Summarize",
        context: "rows",
        label: "L".repeat(300),
        chat_id: "forged",
      }),
    ).toEqual({
      kind: "request",
      id: "c9",
      method: "agent.request",
      params: { prompt: "Summarize", context: "rows", label: "L".repeat(200) },
    });
    expect(parse("agent.request", { prompt: "  " })).toBeNull();
    expect(parse("agent.request", { prompt: "p", context: 1 })).toBeNull();
    expect(
      parse("agent.request", {
        prompt: "p",
        context: "x".repeat(APP_MAX_AGENT_REQUEST_CHARS - 3),
      }),
    ).not.toBeNull();
    expect(
      parse("agent.request", {
        prompt: "p",
        context: "x".repeat(APP_MAX_AGENT_REQUEST_CHARS - 2),
      }),
    ).toBeNull();
    expect(
      parse("agent.request", {
        prompt: "p",
        context: "x".repeat(APP_MAX_AGENT_REQUEST_CHARS),
      }),
    ).toBeNull();
  });

  it("answers broker methods a host did not grant as unsupported", async () => {
    const posted: AppEnvelope[] = [];
    const frame = {
      contentWindow: { postMessage: (m: AppEnvelope) => posted.push(m) },
    } as unknown as HTMLIFrameElement;
    const target = new EventTarget() as unknown as Window;
    const host = new AppBridgeHost({
      ...binding,
      getFrame: () => frame,
      handlers: { ready: () => ({ appearance: "light", features: [] }) },
    });
    host.attach(target);
    const send = (data: unknown) =>
      target.dispatchEvent(
        new MessageEvent("message", {
          data,
          source: frame.contentWindow,
          origin: "null",
        }),
      );
    send(env({ id: "c1", method: "ready", params: {} }));
    await new Promise((r) => setTimeout(r, 0));
    send(
      env({
        id: "c2",
        method: "capability",
        params: { op: "describe", params: {} },
      }),
    );
    await new Promise((r) => setTimeout(r, 0));
    expect(posted.find((m) => m.id === "c2")?.error).toEqual({
      code: "unsupported",
      message: "capability not granted",
    });
  });
});

describe("appSdkRuntime serialization", () => {
  it("serializes the runtime and UI kit as one self-contained script", () => {
    const source = appSdkRuntime.toString();
    expect(source.startsWith("function(config,capture){")).toBe(true);
    expect(source).toContain("rf-ui-table");
    expect(source).not.toMatch(/<\/script|<!--/i);
  });
});
