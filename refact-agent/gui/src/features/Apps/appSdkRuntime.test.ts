import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";
import { buildAppDocument } from "./appDocument";
import type { AppEnvelope } from "./appSdk";

// One frame per file: happy-dom frames share HTMLCanvasElement.prototype, which
// the runtime seals once, so every case drives the same live SDK instance.
describe("appSdkRuntime broker API", () => {
  type Update = { type: string; data?: unknown; code?: string };
  type Sdk = {
    ready: () => Promise<unknown>;
    readonly features: string[];
    describe: () => Promise<unknown>;
    data: {
      query: (name: unknown, options?: unknown) => Promise<unknown>;
      upsert: (name: unknown, options?: unknown) => Promise<unknown>;
      delete: (name: unknown, options?: unknown) => Promise<unknown>;
    };
    tools: {
      list: () => Promise<unknown>;
      call: (name: unknown, args?: unknown) => Promise<unknown>;
    };
    query: (resource: unknown, options?: unknown) => Promise<unknown>;
    subscribe: (
      resource: unknown,
      options: unknown,
      handler: (update: Update) => void,
    ) => () => void;
    agent: { request: (options: unknown) => Promise<unknown> };
    onPresent: (handler: (payload: unknown) => void) => () => void;
    on: (name: string, handler: (payload: unknown) => void) => () => void;
    ui: {
      table: (options: unknown) => { el: HTMLElement };
      status: (options: unknown) => { el: HTMLElement };
    };
  };
  const channel = "fedcba9876543210";
  const tick = () => new Promise((r) => setTimeout(r, 0));

  function mount() {
    const doc = buildAppDocument({
      channel,
      generation: 1,
      appearance: "light",
      html: "<main id=app></main>",
    });
    const frame = document.createElement("iframe");
    document.body.appendChild(frame);
    const win = frame.contentWindow;
    if (!win) throw new Error("no frame window");
    const posted = vi.spyOn(win.parent, "postMessage");
    win.document.open();
    win.document.write(doc);
    win.document.close();
    const sent = () =>
      posted.mock.calls
        .map(([data]) => data as unknown as AppEnvelope)
        .filter((data) => data.channel === channel);
    const send = (fields: Record<string, unknown>) =>
      win.dispatchEvent(
        new MessageEvent("message", {
          source: win.parent,
          data: { type: "refact-app", v: 1, channel, generation: 1, ...fields },
        }),
      );
    const last = (method: string) => {
      const request = sent()
        .filter((m) => m.kind === "request" && m.method === method)
        .at(-1);
      if (!request) throw new Error(`missing ${method}`);
      return request;
    };
    const respond = (method: string, result: unknown) =>
      send({ kind: "response", id: last(method).id, ok: true, result });
    const notify = (method: string, params: unknown) =>
      send({ kind: "notification", method, params });
    const sdk = (win as unknown as { refactApp: Sdk }).refactApp;
    return { frame, win, posted, sent, send, last, respond, notify, sdk };
  }

  let app: ReturnType<typeof mount>;
  beforeAll(async () => {
    app = mount();
    await tick();
    app.respond("ready", {
      appearance: "light",
      state: null,
      features: ["data", "tools", "resources", 7],
    });
    await app.sdk.ready();
  });
  afterAll(() => {
    app.frame.remove();
    app.posted.mockRestore();
  });

  it("brokers data, tools, resources and agent requests by name only", async () => {
    const { sent, send, last, respond, sdk } = app;
    {
      expect(sdk.features).toEqual(["data", "tools", "resources"]);
      expect(Object.isFrozen(sdk) && Object.isFrozen(sdk.data)).toBe(true);
      const query = sdk.data.query("builds", { limit: 5, dataset: "spoofed" });
      await tick();
      expect(last("capability").params).toEqual({
        op: "query",
        params: { limit: 5, dataset: "builds" },
      });
      respond("capability", { rows: [{ id: 1 }] });
      await expect(query).resolves.toEqual({ rows: [{ id: 1 }] });
      const upsert = sdk.data.upsert("builds", { rows: [{ id: 2 }] });
      await tick();
      expect(last("capability").params).toEqual({
        op: "upsert",
        params: { rows: [{ id: 2 }], dataset: "builds" },
      });
      respond("capability", { upserted: 1 });
      await expect(upsert).resolves.toEqual({ upserted: 1 });
      const call = sdk.tools.call("search", { q: "x" });
      await tick();
      expect(last("capability").params).toEqual({
        op: "call",
        params: { tool: "search", arguments: { q: "x" } },
      });
      send({
        kind: "response",
        id: last("capability").id,
        ok: false,
        error: { code: "denied", message: "tool not granted" },
      });
      await expect(call).rejects.toMatchObject({
        code: "denied",
        message: "tool not granted",
      });
      const list = sdk.tools.list();
      await tick();
      expect(last("capability").params).toEqual({
        op: "describe",
        params: {},
      });
      respond("capability", { tools: [{ name: "search" }], datasets: [] });
      await expect(list).resolves.toEqual([{ name: "search" }]);
      const resource = sdk.query("git.status", { path: "src" });
      await tick();
      expect(last("capability").params).toEqual({
        op: "resource",
        params: { path: "src", resource: "git.status" },
      });
      respond("capability", { files: [] });
      await expect(resource).resolves.toEqual({ files: [] });
      const agent = sdk.agent.request({
        prompt: "Explain the failure",
        context: "build 42",
        label: "Builds",
      });
      await tick();
      expect(last("agent.request").params).toEqual({
        prompt: "Explain the failure",
        context: "build 42",
        label: "Builds",
      });
      respond("agent.request", { staged: true, sent: false });
      await expect(agent).resolves.toEqual({ staged: true, sent: false });
      const before = sent().length;
      await expect(sdk.data.query("", {})).rejects.toMatchObject({
        code: "invalid_request",
      });
      await expect(sdk.data.delete("builds", [1])).rejects.toMatchObject({
        code: "invalid_request",
      });
      await expect(sdk.agent.request({})).rejects.toMatchObject({
        code: "invalid_request",
      });
      expect(sent()).toHaveLength(before);
    }
  });

  it("delivers subscriptions until they end or are unsubscribed", async () => {
    const { last, respond, notify, send, sdk } = app;
    {
      const updates: Update[] = [];
      const stop = sdk.subscribe(
        "git.status",
        { path: "src", intervalMs: 3000 },
        (update) => updates.push(update),
      );
      await tick();
      expect(last("subscribe").params).toEqual({
        resource: "git.status",
        options: { path: "src" },
        intervalMs: 3000,
      });
      respond("subscribe", { subscription: "s1", data: { clean: true } });
      await tick();
      notify("subscription", { subscription: "s1", type: "data", data: 2 });
      notify("subscription", { subscription: "s9", type: "data", data: 9 });
      notify("subscription", {
        subscription: "s1",
        type: "error",
        error: { code: "failed", message: "busy" },
      });
      expect(updates).toEqual([
        { type: "data", data: { clean: true } },
        { type: "data", data: 2 },
        { type: "error", code: "failed", message: "busy" },
      ]);
      stop();
      await tick();
      expect(last("unsubscribe").params).toEqual({ subscription: "s1" });
      notify("subscription", { subscription: "s1", type: "data", data: 3 });
      expect(updates).toHaveLength(3);

      const ended: Update[] = [];
      sdk.subscribe("logs", undefined, (update) => ended.push(update));
      await tick();
      respond("subscribe", { subscription: "s2", data: [] });
      await tick();
      notify("subscription", {
        subscription: "s2",
        type: "end",
        error: { code: "view_replaced", message: "The app view was replaced" },
      });
      notify("subscription", { subscription: "s2", type: "data", data: [1] });
      expect(ended).toEqual([
        { type: "data", data: [] },
        {
          type: "end",
          code: "view_replaced",
          message: "The app view was replaced",
        },
      ]);

      const refused: Update[] = [];
      sdk.subscribe("secrets", {}, (update) => refused.push(update));
      await tick();
      send({
        kind: "response",
        id: last("subscribe").id,
        ok: false,
        error: { code: "denied", message: "resource not approved" },
      });
      await tick();
      expect(refused).toEqual([
        { type: "end", code: "denied", message: "resource not approved" },
      ]);
      expect(() => sdk.subscribe("r", {}, "nope" as never)).toThrow(/handler/);
    }
  });

  it("raises agent presentation and ships the UI kit into the frame", () => {
    const { win, notify, sdk } = app;
    {
      const presented: unknown[] = [];
      const raw: unknown[] = [];
      const off = sdk.onPresent((payload) => presented.push(payload));
      sdk.on("data:present", (payload) => raw.push(payload));
      notify("data", { name: "present", payload: { view: "timeline" } });
      notify("data", { name: "other", payload: { view: "nope" } });
      off();
      notify("data", { name: "present", payload: { view: "table" } });
      expect(presented).toEqual([{ view: "timeline" }]);
      expect(raw).toEqual([{ view: "timeline" }, { view: "table" }]);
      const table = sdk.ui.table({
        columns: ["name"],
        rows: [{ name: "<b>bold</b>" }],
      });
      win.document.getElementById("app")?.append(table.el);
      expect(table.el.ownerDocument).toBe(win.document);
      expect(win.document.querySelector("td")?.textContent).toBe("<b>bold</b>");
      expect(win.document.querySelector("td b")).toBeNull();
      const style = win.document.getElementById("refact-app-ui");
      expect(style?.parentElement).toBe(win.document.head);
      expect(style?.previousElementSibling?.id).toBe("refact-app-theme-tokens");
      expect(document.getElementById("refact-app-ui")).toBeNull();
    }
  });
});
