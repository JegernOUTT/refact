import { http, HttpResponse } from "msw";
import { afterEach, expect, it, vi } from "vitest";
import { act } from "react-dom/test-utils";
import { server } from "../../utils/mockServer";
import { cleanup, render, screen, waitFor } from "../../utils/test-utils";
import { setUpStore } from "../../app/store";
import { AppSurface } from "./AppSurface";
import { appsApi } from "../../services/refact/apps";
import { isAppRecord } from "../../services/refact/apps";
import { chatSnapshot } from "../../__tests__/chatBusFixture";
import { applyChatEvent } from "../Chat/Thread/actions";
import { stopEventBus } from "../../services/refact/eventBus/store";
import { encodeVariant } from "../../services/refact/eventBus/variant";
import { AppRail } from "./AppRail";
import { appViews, appViewsBusFixture, emptyViews } from "./appViewsBusFixture";
import { appBindingPending } from "./appsSlice";
import { setThemeMode } from "../Config/configSlice";
import type { ReactNode } from "react";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";

const hostTokens = vi.hoisted(() => ({
  current: {
    "--rf-bg": "#0c0d0f",
    "--rf-color-fg": "rgba(255, 255, 255, 0.92)",
    "--rf-color-accent": "#7f93d8",
    "--rf-app-font-size": "13px",
  } as Record<string, string>,
}));
type HappyWindow = Window & {
  happyDOM?: { settings: { disableJavaScriptEvaluation: boolean } };
};
const happy = (window as HappyWindow).happyDOM;
if (happy) happy.settings.disableJavaScriptEvaluation = true;
const stores: ReturnType<typeof setUpStore>[] = [];
afterEach(async () => {
  cleanup();
  for (const store of stores.splice(0)) {
    store.dispatch(stopEventBus());
    await Promise.all(store.dispatch(appsApi.util.getRunningMutationsThunk()));
    store.dispatch(appsApi.util.resetApiState());
  }
  vi.useRealTimers();
});
function surfaceStore(ready = true) {
  const store = setUpStore({
    config: {
      host: "web",
      lspPort: 9494,
      lspUrl: "http://127.0.0.1:9494",
      themeProps: {},
    },
  });
  if (ready) store.dispatch(applyChatEvent(chatSnapshot("owner")));
  stores.push(store);
  return store;
}
const realComputedStyle = window.getComputedStyle.bind(window);
vi.spyOn(window, "getComputedStyle").mockImplementation((element, pseudo) => {
  if (!(element instanceof HTMLElement) || !element.dataset.appSurface)
    return realComputedStyle(element, pseudo);
  const values: Partial<Record<string, string>> = {
    ...hostTokens.current,
    "font-size": hostTokens.current["--rf-app-font-size"],
  };
  return {
    getPropertyValue: (name: string) => values[name] ?? "",
  } as CSSStyleDeclaration;
});
vi.mock("./appDocument", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./appDocument")>();
  return {
    ...actual,
    buildAppDocument: (
      options: Parameters<typeof actual.buildAppDocument>[0],
    ) =>
      actual
        .buildAppDocument(options)
        .replace("<script>", '<script type="application/x-test">'),
  };
});

const catalogApp = (active_revision = "published", appId = "board") => ({
  slug: "board",
  manifest: {
    schema_version: 1,
    app_id: appId,
    name: "Board",
    description: "",
    entrypoint: "index.html",
    actions: [],
    permissions: [],
    sources: [],
  },
  revision: "draft",
  active_revision,
});

function surfaceBus(admitViews = true, appId = "board") {
  let activeRevision = "published";
  const fixture = appViewsBusFixture(
    () => ({ apps: [catalogApp(activeRevision, appId)], diagnostics: [] }),
    admitViews,
  );
  return {
    ...fixture,
    publish: (revision: string) => {
      activeRevision = revision;
      fixture.pushCatalog();
    },
  };
}

it("keeps a ready bridge and sequential CAS revisions across targeted state events", async () => {
  const bus = surfaceBus();
  const stateReads: unknown[] = [];
  let documents = 0;
  let revision = 0;
  const expected: number[] = [];
  server.use(
    http.get("*/v1/apps/board/document", () => {
      documents++;
      return HttpResponse.json({
        app_id: "board",
        revision: "published",
        html: "<p>Board</p>",
        sources: [],
        state: { revision, value: { revision } },
      });
    }),
    http.post("*/v1/apps/commands", async ({ request }) => {
      const command = (await request.json()) as Record<string, unknown>;
      expect(new URL(request.url).searchParams.get("chat_id")).toBe("owner");
      if (command.action === "view_register")
        return HttpResponse.json({
          view_id: command.view_id,
          view_token: "secret",
          generation: "uuid",
          revision: "published",
        });
      if (command.action === "state_get") {
        stateReads.push(command);
        return HttpResponse.json({ revision, value: { card: 7 } });
      }
      if (command.action === "state_set") {
        expected.push(Number(command.expected_revision));
        revision++;
        return HttpResponse.json({ revision, value: command.value });
      }
      return HttpResponse.json({ removed: true });
    }),
  );
  const store = surfaceStore();
  bus.start(store);
  const view = render(
    <AppSurface appId="board" bindingId="binding" chatId="owner" />,
    { store },
  );
  const frame = await screen.findByTitle<HTMLIFrameElement>("board");
  const srcdoc = frame.getAttribute("srcdoc") ?? "";
  const match = /"channel":"([a-z0-9]+)"/.exec(srcdoc);
  if (!match) throw new Error("SDK channel missing from generated document");
  const channel = match[1];
  const target = frame.contentWindow;
  if (!target) throw new Error("iframe window missing");
  const post = vi.spyOn(target, "postMessage");
  const send = async (id: string, method: string, params: unknown) => {
    act(() => {
      window.dispatchEvent(
        new MessageEvent("message", {
          source: target,
          origin: "null",
          data: {
            type: "refact-app",
            v: 1,
            channel,
            generation: 1,
            kind: "request",
            id,
            method,
            params,
          },
        }),
      );
    });
    await waitFor(() =>
      expect(
        post.mock.calls.some((args) => {
          const data: unknown = args[0];
          return isAppRecord(data) && data.id === id && data.ok === true;
        }),
      ).toBe(true),
    );
  };
  await send("c1", "ready", { sdkVersion: "1.0.0" });
  await send("c4", "state.get", {});
  expect(
    post.mock.calls.filter(
      ([data]) => isAppRecord(data) && data.method === "state",
    ),
  ).toHaveLength(0);
  expect(post.mock.calls.map((args) => args[0] as unknown)).toContainEqual(
    expect.objectContaining({
      id: "c4",
      ok: true,
      result: { state: { card: 7 }, revision: 0 },
    }),
  );
  await send("c2", "state.set", { state: { card: 1 } });
  const stateEvent = {
    generation: "events",
    seq: 1,
    kind: "state_changed",
    data: {
      app_id: "board",
      scope: { type: "binding", binding_id: "binding" },
      revision: 2,
    },
  };
  revision++;
  act(() => bus.pushViews(appViews([stateEvent]), "owner"));
  await waitFor(() => expect(stateReads).toHaveLength(2));
  act(() => bus.pushViews(appViews([stateEvent]), "owner"));
  expect(documents).toBe(1);
  expect(frame.getAttribute("srcdoc")).toBe(srcdoc);
  await waitFor(() =>
    expect(post.mock.calls.map(([data]) => data as unknown)).toContainEqual(
      expect.objectContaining({
        method: "state",
        params: { state: { card: 7 }, revision: 2 },
      }),
    ),
  );
  await send("c3", "state.set", { state: { card: 2 } });
  await send("c5", "state.get", {});
  expect(
    post.mock.calls
      .map(([data]) => data as unknown)
      .filter((data) => isAppRecord(data) && data.method === "state"),
  ).toEqual([
    expect.objectContaining({ params: { state: { card: 1 }, revision: 1 } }),
    expect.objectContaining({ params: { state: { card: 7 }, revision: 2 } }),
    expect.objectContaining({ params: { state: { card: 2 }, revision: 3 } }),
  ]);
  expect(expected).toEqual([0, 2]);
  expect(stateReads).toHaveLength(3);
  const source = {
    app_id: "board",
    source_id: "metrics",
    channel: "cpu",
    generation: "source-generation",
    seq: 2,
    status: "data",
    data: { load: 42 },
  };
  const first = { ...source, seq: 1, data: { load: 10 } };
  const third = { ...source, seq: 3, data: { load: 99 } };
  const sourceEvent = (seq: number, data: unknown) => ({
    generation: "events",
    seq,
    kind: "source",
    data,
  });
  await act(async () => {
    bus.pushViews(
      appViews([sourceEvent(2, first), sourceEvent(3, source)], [source]),
      "owner",
    );
    bus.pushViews(
      appViews([sourceEvent(3, source), sourceEvent(4, third)], [third]),
      "owner",
    );
    await Promise.resolve();
  });
  const sourceNotifications = post.mock.calls
    .map((args) => args[0] as unknown)
    .filter((value) => isAppRecord(value) && value.method === "data");
  expect(sourceNotifications).toMatchObject(
    [first, source, third].map((payload) => ({
      params: { name: "cpu", payload },
    })),
  );
  view.unmount();
  post.mockRestore();
});

function mockApp(
  onCommand?: (command: Record<string, unknown>) => void,
  admitViews = true,
  appId = "board",
  reply?: (command: Record<string, unknown>, url: URL) => Response | undefined,
  sources: unknown[] = [],
) {
  const bus = surfaceBus(admitViews, appId);
  let activeRevision = "published";
  let viewId: unknown;
  let generation = "uuid";
  let registrations = 0;
  let documents = 0;
  server.use(
    http.get(`*/v1/apps/${appId}/document`, ({ request }) => {
      documents++;
      return HttpResponse.json({
        app_id: appId,
        revision: new URL(request.url).searchParams.get("revision"),
        html: "<style>:root{--rf-color-accent:red}</style><p>Board</p>",
        sources,
        state: { revision: 0, value: { count: 3 } },
      });
    }),
    http.post("*/v1/apps/commands", async ({ request }) => {
      const command = (await request.json()) as Record<string, unknown>;
      onCommand?.(command);
      if (command.action === "view_register") {
        viewId = command.view_id;
        registrations++;
        generation = registrations === 1 ? "uuid" : `uuid-${registrations}`;
        const chatId =
          new URL(request.url).searchParams.get("chat_id") ?? undefined;
        bus.pushViews(
          appViews(
            [],
            [],
            [
              {
                view_id: viewId,
                app_id: appId,
                generation,
                revision: activeRevision,
              },
            ],
          ),
          chatId,
        );
        return HttpResponse.json({
          view_id: command.view_id,
          view_token: `secret-${registrations}`,
          generation,
          revision: activeRevision,
        });
      }
      const custom = reply?.(command, new URL(request.url));
      if (custom) return custom;
      if (command.action === "state_get")
        return HttpResponse.json({ revision: 1, value: { fresh: true } });
      return HttpResponse.json([]);
    }),
  );
  return {
    bus,
    documents: () => documents,
    viewId: () => viewId,
    publish: (revision: string) => {
      activeRevision = revision;
      bus.publish(revision);
    },
  };
}

function startSurface(bus: ReturnType<typeof surfaceBus>, ready = true) {
  const store = surfaceStore(ready);
  bus.start(store);
  return store;
}

function TokenHost({ children }: { children: ReactNode }) {
  return <div data-appearance="dark">{children}</div>;
}

async function readySurface() {
  const frame = await screen.findByTitle<HTMLIFrameElement>("board");
  const channel = /"channel":"([a-z0-9]+)"/.exec(frame.srcdoc)?.[1];
  const target = frame.contentWindow;
  if (!channel || !target) throw new Error("frame not ready");
  const post = vi.spyOn(target, "postMessage");
  const send = (fields: Record<string, unknown>) => {
    act(() => {
      window.dispatchEvent(
        new MessageEvent("message", {
          source: target,
          origin: "null",
          data: {
            type: "refact-app",
            v: 1,
            channel,
            generation: 1,
            kind: "request",
            ...fields,
          },
        }),
      );
    });
  };
  const response = async (id: string) => {
    await waitFor(() =>
      expect(
        post.mock.calls.some(
          ([data]) =>
            isAppRecord(data) && data.id === id && data.kind === "response",
        ),
      ).toBe(true),
    );
    return post.mock.calls
      .map(([data]) => data as unknown)
      .find((data) => isAppRecord(data) && data.id === id);
  };
  send({ id: "c1", method: "ready", params: {} });
  await response("c1");
  return { frame, post, send, response };
}

it("never rolls state or the next CAS back when a delayed GET loses to SET", async () => {
  const { bus } = mockApp();
  let release: (() => void) | undefined;
  const expected: unknown[] = [];
  server.use(
    http.post("*/v1/apps/commands", async ({ request }) => {
      const command = (await request.json()) as Record<string, unknown>;
      if (command.action === "view_register")
        return HttpResponse.json({
          view_id: command.view_id,
          view_token: "secret",
          generation: "uuid",
          revision: "published",
        });
      if (command.action === "state_get") {
        await new Promise<void>((resolve) => {
          release = resolve;
        });
        return HttpResponse.json({ revision: 1, value: { count: 1 } });
      }
      if (command.action === "state_set") {
        expected.push(command.expected_revision);
        return HttpResponse.json({
          revision: expected.length + 1,
          value: command.value,
        });
      }
      return HttpResponse.json([]);
    }),
  );
  render(<AppSurface appId="board" bindingId="binding" chatId="owner" />, {
    store: startSurface(bus),
  });
  const { post, send, response } = await readySurface();
  send({ id: "c2", method: "state.get", params: {} });
  await waitFor(() => expect(release).toBeDefined());
  send({ id: "c3", method: "state.set", params: { state: { count: 2 } } });
  await response("c3");
  release?.();
  await response("c2");
  send({ id: "c4", method: "state.set", params: { state: { count: 3 } } });
  await response("c4");
  expect(expected).toEqual([0, 2]);
  expect(post.mock.calls.map(([data]) => data as unknown)).not.toContainEqual(
    expect.objectContaining({
      method: "state",
      params: expect.objectContaining({ state: { count: 1 } }) as unknown,
    }),
  );
});

it("keeps the same iframe and local draft after capture fails and reports the error", async () => {
  const commands: Record<string, unknown>[] = [];
  const { bus, viewId } = mockApp((command) => commands.push(command));
  render(<AppSurface appId="board" bindingId="binding" chatId="owner" />, {
    store: startSurface(bus),
  });
  const { frame, post, send } = await readySurface();
  const draft = frame.contentDocument?.createElement("input");
  if (!draft || !frame.contentDocument)
    throw new Error("frame document missing");
  frame.contentDocument.body.appendChild(draft);
  draft.value = "unsaved draft";
  const srcdoc = frame.srcdoc;
  act(() =>
    bus.pushViews(
      appViews([
        {
          generation: "stream",
          seq: 1,
          kind: "view_request",
          data: {
            view_id: viewId(),
            generation: "uuid",
            method: "capture",
            request_id: "capture-1",
          },
        },
      ]),
      "owner",
    ),
  );
  await waitFor(() =>
    expect(post.mock.calls.map(([data]) => data as unknown)).toContainEqual(
      expect.objectContaining({ kind: "request", method: "capture" }),
    ),
  );
  const capture = post.mock.calls
    .map(([data]) => data as unknown)
    .find((data) => isAppRecord(data) && data.method === "capture");
  if (!isAppRecord(capture)) throw new Error("capture request missing");
  send({
    kind: "response",
    id: capture.id,
    ok: false,
    error: { code: "capture_failed", message: "canvas unavailable" },
  });
  await waitFor(() =>
    expect(commands).toContainEqual(
      expect.objectContaining({
        action: "capture_response",
        request_id: "capture-1",
        data_url: null,
        error: "canvas unavailable",
      }),
    ),
  );
  expect(screen.getByRole("status").textContent).toContain("Screenshot failed");
  expect(screen.getByTitle("board")).toBe(frame);
  expect(frame.srcdoc).toBe(srcdoc);
  expect(frame.contentDocument.body.contains(draft)).toBe(true);
  expect(draft.value).toBe("unsaved draft");
});

it("routes focus and close only for the matching view generation and host scope", async () => {
  const { bus, viewId } = mockApp();
  const onFocus = vi.fn();
  const onClose = vi.fn();
  render(
    <AppSurface
      appId="board"
      bindingId="binding"
      chatId="owner"
      onFocus={onFocus}
      onClose={onClose}
    />,
    { store: startSurface(bus) },
  );
  const { frame } = await readySurface();
  const event = (
    seq: number,
    method: string,
    generation = "uuid",
    id: unknown = viewId(),
  ) =>
    act(() =>
      bus.pushViews(
        appViews([
          {
            generation: "stream",
            seq,
            kind: "view_request",
            data: { view_id: id, generation, method },
          },
        ]),
        "owner",
      ),
    );
  event(1, "focus", "old");
  event(2, "close", "uuid", "other-view");
  event(3, "focus");
  await waitFor(() => expect(onFocus).toHaveBeenCalledOnce());
  expect(window.document.activeElement).toBe(frame);
  expect(onClose).not.toHaveBeenCalled();
  event(3, "focus");
  event(4, "close");
  await waitFor(() => expect(onClose).toHaveBeenCalledOnce());
  expect(onFocus).toHaveBeenCalledOnce();
});

it("fills the pane and ships tokens, base styles and the actual appearance initially", async () => {
  const { bus } = mockApp();
  const store = startSurface(bus);
  store.dispatch(setThemeMode("dark"));
  render(
    <TokenHost>
      <AppSurface appId="board" bindingId="binding" chatId="owner" />
    </TokenHost>,
    { store },
  );
  const frame = await screen.findByTitle<HTMLIFrameElement>("board");
  const root = frame.closest("[data-app-surface]");
  expect(root?.className).toMatch(/root/);
  expect(frame.className).toMatch(/frame/);
  const srcdoc = frame.getAttribute("srcdoc") ?? "";
  expect(srcdoc).toContain('data-refact-appearance="dark"');
  expect(srcdoc).toContain('<meta name="color-scheme" content="dark">');
  expect(srcdoc).toContain('"appearance":"dark"');
  expect(srcdoc).toMatch(
    /<style id="refact-app-theme-tokens">:root\{[^<]*--rf-bg:#0c0d0f;/,
  );
  expect(srcdoc).toContain("--rf-color-accent:#7f93d8;");
  expect(srcdoc).toContain('<style id="refact-app-theme-base">');
  expect(srcdoc.indexOf("refact-app-theme-tokens")).toBeLessThan(
    srcdoc.indexOf("--rf-color-accent:red"),
  );
});

it("pushes live theme tokens without rebuilding the iframe document", async () => {
  const { bus, documents } = mockApp();
  const store = startSurface(bus);
  store.dispatch(setThemeMode("dark"));
  render(
    <TokenHost>
      <AppSurface appId="board" bindingId="binding" chatId="owner" />
    </TokenHost>,
    { store },
  );
  const frame = await screen.findByTitle<HTMLIFrameElement>("board");
  const srcdoc = frame.getAttribute("srcdoc") ?? "";
  const channel = /"channel":"([a-z0-9]+)"/.exec(srcdoc)?.[1];
  const target = frame.contentWindow;
  if (!channel || !target) throw new Error("frame not ready");
  const post = vi.spyOn(target, "postMessage");
  act(() => {
    window.dispatchEvent(
      new MessageEvent("message", {
        source: target,
        origin: "null",
        data: {
          type: "refact-app",
          v: 1,
          channel,
          generation: 1,
          kind: "request",
          id: "c1",
          method: "ready",
          params: { sdkVersion: "1.0.0" },
        },
      }),
    );
  });
  await waitFor(() =>
    expect(post.mock.calls.map((args) => args[0] as unknown)).toContainEqual(
      expect.objectContaining({
        id: "c1",
        ok: true,
        result: expect.objectContaining({
          appearance: "dark",
          tokens: expect.objectContaining({ "--rf-bg": "#0c0d0f" }) as unknown,
        }) as unknown,
      }),
    ),
  );
  const fetched = documents();
  act(() => {
    hostTokens.current = {
      ...hostTokens.current,
      "--rf-bg": "#fcfcfd",
      "--rf-color-fg": "rgba(0, 0, 0, 0.88)",
    };
    store.dispatch(setThemeMode("light"));
  });
  await waitFor(() =>
    expect(post.mock.calls.map((args) => args[0] as unknown)).toContainEqual(
      expect.objectContaining({
        kind: "notification",
        method: "theme",
        params: expect.objectContaining({
          appearance: "light",
          tokens: expect.objectContaining({
            "--rf-bg": "#fcfcfd",
            "--rf-color-fg": "rgba(0, 0, 0, 0.88)",
          }) as unknown,
        }) as unknown,
      }),
    ),
  );
  expect(screen.getByTitle("board")).toBe(frame);
  expect(frame.getAttribute("srcdoc")).toBe(srcdoc);
  expect(documents()).toBe(fetched);
  post.mockRestore();
});

it("waits for a pending binding before fetching or registering the view", async () => {
  const commands: string[] = [];
  const { bus, documents } = mockApp((command) =>
    commands.push(String(command.action)),
  );
  const store = startSurface(bus);
  store.dispatch(appBindingPending({ bindingId: "binding", pending: true }));
  render(<AppSurface appId="board" bindingId="binding" chatId="owner" />, {
    store,
  });
  expect(screen.getByRole("status").textContent).toContain("Loading app");
  await new Promise((resolve) => setTimeout(resolve, 50));
  expect(documents()).toBe(0);
  expect(commands).not.toContain("view_register");
  act(() => {
    store.dispatch(appBindingPending({ bindingId: "binding", pending: false }));
  });
  await screen.findByTitle("board");
  expect(commands).toContain("view_register");
});

it("contains fill CSS so the iframe never falls back to 300px", () => {
  const css = readFileSync(resolve(__dirname, "AppSurface.module.css"), "utf8");
  const block = (name: string) =>
    new RegExp(`\\.${name} \\{([^}]*)\\}`).exec(css)?.[1] ?? "";
  for (const name of ["root", "surface", "frame"]) {
    expect(block(name)).toContain("flex: 1 1 auto");
    expect(block(name)).toContain("width: 100%");
    expect(block(name)).toContain("min-width: 0");
  }
  expect(block("root")).toContain("align-self: stretch");
  expect(block("frame")).toContain("background: var(--rf-bg)");
});

const UUID_V4_RE =
  /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;

it("action.request sends a valid uuid v4 request_id without crypto.randomUUID", async () => {
  const original = crypto.randomUUID; // eslint-disable-line @typescript-eslint/unbound-method
  Object.defineProperty(crypto, "randomUUID", {
    value: undefined,
    configurable: true,
    writable: true,
  });
  try {
    const commands: Record<string, unknown>[] = [];
    const { bus } = mockApp((command) => commands.push(command));
    render(<AppSurface appId="board" bindingId="binding" chatId="owner" />, {
      store: startSurface(bus),
    });
    const { send, response } = await readySurface();
    send({ id: "c10", method: "action.request", params: { name: "deploy" } });
    await response("c10");
    const action = commands.find((c) => c.action === "action_request");
    expect(action).toBeDefined();
    // eslint-disable-next-line @typescript-eslint/no-non-null-assertion
    expect(action!.action_id).toBe("deploy");
    // eslint-disable-next-line @typescript-eslint/no-non-null-assertion
    expect(action!.request_id).toMatch(UUID_V4_RE);
  } finally {
    Object.defineProperty(crypto, "randomUUID", {
      value: original,
      configurable: true,
      writable: true,
    });
  }
});

it("waits for the host chat and the admitted, exact view snapshot before making any Apps HTTP calls", async () => {
  const commands: Record<string, unknown>[] = [];
  const { bus, documents } = mockApp(
    (command) => commands.push(command),
    false,
  );
  const store = startSurface(bus, false);
  const view = render(<AppSurface appId="board" scopeChatId="owner" />, {
    store,
  });
  await waitFor(() =>
    expect(bus.controls.flatMap(({ replace }) => replace ?? [])).toEqual([
      {
        topic: "apps.catalog",
        scope: { kind: "project", project_id: "project-test" },
      },
    ]),
  );
  expect(commands).toEqual([]);
  expect(documents()).toBe(0);
  act(() => {
    store.dispatch(applyChatEvent(chatSnapshot("owner")));
  });
  await waitFor(() => expect(bus.viewInterest("owner")).toBeDefined());
  expect(commands).toEqual([]);
  expect(documents()).toBe(0);
  act(() => bus.pushViews(emptyViews, "owner"));
  await screen.findByTitle("board");
  const register = commands.find(({ action }) => action === "view_register");
  if (!register || typeof register.view_id !== "string")
    throw new Error("view not registered");
  expect(register.view_id).toMatch(UUID_V4_RE);
  expect(register).not.toHaveProperty("chat_id");
  expect(register).not.toHaveProperty("binding_id");
  expect(bus.viewInterest("owner")?.scope).toEqual({
    kind: "project",
    project_id: "project-test",
    chat_id: "owner",
    variant: encodeVariant("view", {
      view_id: register.view_id,
      app_id: "board",
    }),
  });
  expect(documents()).toBe(1);
  view.unmount();
  await waitFor(() => expect(bus.viewInterest("owner")).toBeUndefined());
  expect(commands.map(({ action }) => action)).toEqual([
    "view_register",
    "view_presence",
  ]);
});

it("uses canonical UUIDs and the exact binding selector for a bound surface", async () => {
  const appId = "2087a133-c93d-4dfd-a39c-2f692f77fdf0";
  const bindingId = "7482f48b-eed5-4bd9-8064-24c69961cc7a";
  const commands: Record<string, unknown>[] = [];
  const { bus, viewId } = mockApp(
    (command) => commands.push(command),
    true,
    appId,
  );
  render(<AppSurface appId={appId} bindingId={bindingId} chatId="owner" />, {
    store: startSurface(bus),
  });
  await screen.findByTitle(appId);
  expect(commands[0]).toMatchObject({
    action: "view_register",
    app_id: appId,
    binding_id: bindingId,
    chat_id: "owner",
  });
  expect(bus.viewInterest("owner")?.scope).toEqual({
    kind: "project",
    project_id: "project-test",
    chat_id: "owner",
    variant: encodeVariant("view", {
      view_id: viewId(),
      app_id: appId,
      binding_id: bindingId,
    }),
  });
});

it("reads a new document only for an active published revision change", async () => {
  const commands: Record<string, unknown>[] = [];
  const { bus, documents, publish } = mockApp((command) =>
    commands.push(command),
  );
  render(<AppSurface appId="board" />, { store: startSurface(bus) });
  const first = await screen.findByTitle("board");
  await act(async () => {
    bus.pushCatalog();
    await Promise.resolve();
  });
  expect(screen.getByTitle("board")).toBe(first);
  expect(documents()).toBe(1);
  act(() => publish("next-publication"));
  await waitFor(() => expect(screen.getByTitle("board")).not.toBe(first));
  expect(documents()).toBe(2);
  expect(
    commands.filter(({ action }) => action === "view_register"),
  ).toHaveLength(2);
});

it("preserves the iframe and blocks SDK commands while a lost lease is readmitted", async () => {
  const commands: Record<string, unknown>[] = [];
  const { bus, documents } = mockApp(
    (command) => commands.push(command),
    false,
  );
  const store = startSurface(bus);
  render(<AppSurface appId="board" />, { store });
  await waitFor(() => expect(bus.viewInterest()).toBeDefined());
  act(() => bus.pushViews(emptyViews));
  const { frame, send, response } = await readySurface();
  const draft = frame.contentDocument?.createElement("input");
  if (!draft || !frame.contentDocument) throw new Error("frame not ready");
  draft.value = "unsaved";
  frame.contentDocument.body.appendChild(draft);
  const html = frame.srcdoc;
  act(() => bus.close());
  await waitFor(() => expect(bus.requests).toHaveLength(2));
  await waitFor(() =>
    expect(store.getState().eventBus.status).toBe("connected"),
  );
  expect(screen.getByTitle("board")).toBe(frame);
  send({ id: "c2", method: "event.emit", params: { name: "update" } });
  expect(await response("c2")).toMatchObject({ ok: false });
  expect(commands.some(({ action }) => action === "event_emit")).toBe(false);
  act(() => bus.pushViews(emptyViews));
  await waitFor(() =>
    expect(commands).toContainEqual(
      expect.objectContaining({
        action: "view_presence",
        view_token: "secret-2",
        ready: true,
      }),
    ),
  );
  send({ id: "c3", method: "event.emit", params: { name: "update" } });
  expect(await response("c3")).toMatchObject({ ok: true });
  expect(commands.filter(({ action }) => action === "event_emit")).toEqual([
    expect.objectContaining({ view_token: "secret-2" }),
  ]);
  expect(screen.getByTitle("board")).toBe(frame);
  expect(frame.contentDocument.body.contains(draft)).toBe(true);
  expect(draft.value).toBe("unsaved");
  expect(frame.srcdoc).toBe(html);
  expect(commands.filter(({ action }) => action === "state_get")).toEqual([
    expect.objectContaining({
      view_token: "secret-2",
      scope: { type: "standalone" },
    }),
  ]);
  expect(documents()).toBe(1);
});

it("renders catalog and a ready surface without any recurring HTTP for five simulated minutes", async () => {
  const commands: Record<string, unknown>[] = [];
  const { bus, documents } = mockApp((command) => commands.push(command));
  const paths: string[] = [];
  const track = ({ request }: { request: Request }) =>
    paths.push(new URL(request.url).pathname);
  server.events.on("request:start", track);
  vi.useFakeTimers({
    toFake: [
      "Date",
      "setTimeout",
      "clearTimeout",
      "setInterval",
      "clearInterval",
    ],
  });
  try {
    render(
      <>
        <AppRail />
        <AppSurface appId="board" />
      </>,
      { store: startSurface(bus) },
    );
    const waitFake = async (assertion: () => void) => {
      for (let tick = 0; tick < 100; tick++) {
        await act(async () => vi.advanceTimersByTimeAsync(10));
        try {
          assertion();
          return;
        } catch {
          continue;
        }
      }
      assertion();
    };
    await waitFake(() =>
      expect(screen.getByTitle("board")).toBeInTheDocument(),
    );
    const frame = screen.getByTitle<HTMLIFrameElement>("board");
    const channel = /"channel":"([a-z0-9]+)"/.exec(frame.srcdoc)?.[1];
    const target = frame.contentWindow;
    if (!channel || !target) throw new Error("frame not ready");
    await act(() =>
      window.dispatchEvent(
        new MessageEvent("message", {
          origin: "null",
          source: target,
          data: {
            type: "refact-app",
            v: 1,
            channel,
            generation: 1,
            kind: "request",
            id: "c1",
            method: "ready",
            params: {},
          },
        }),
      ),
    );
    await waitFake(() =>
      expect(commands).toContainEqual(
        expect.objectContaining({ action: "view_presence", ready: true }),
      ),
    );
    expect(bus.requests).toHaveLength(1);
    expect(documents()).toBe(1);
    expect(paths).toEqual(
      expect.arrayContaining([
        "/v1/event-bus",
        "/v1/event-bus/control",
        "/v1/apps/board/document",
        "/v1/apps/commands",
      ]),
    );
    const before = [...paths];
    for (let minute = 0; minute < 5; minute++) {
      for (let quarter = 0; quarter < 4; quarter++) {
        await act(async () => {
          bus.heartbeat();
          await vi.advanceTimersByTimeAsync(15_000);
        });
      }
    }
    expect(paths).toEqual(before);
    expect(screen.getByTitle("board")).toBe(frame);
  } finally {
    server.events.removeListener("request:start", track);
  }
});

const frameMessages = (post: { mock: { calls: unknown[][] } }) =>
  post.mock.calls.map(([data]) => data).filter(isAppRecord);

it("brokers capability ops with host-held view credentials and the published revision", async () => {
  const commands: Record<string, unknown>[] = [];
  const chats: (string | null)[] = [];
  const { bus, viewId } = mockApp(
    (command) => commands.push(command),
    true,
    "board",
    (command, url) => {
      if (command.action !== "capability") return;
      chats.push(url.searchParams.get("chat_id"));
      return command.op === "describe"
        ? HttpResponse.json({
            tools: [{ name: "search" }],
            datasets: [{ name: "builds" }],
          })
        : HttpResponse.json({ rows: [{ id: 1 }] });
    },
  );
  render(<AppSurface appId="board" bindingId="binding" chatId="owner" />, {
    store: startSurface(bus),
  });
  const { post, send, response } = await readySurface();
  expect(await response("c1")).toMatchObject({
    result: {
      features: expect.arrayContaining([
        "data",
        "tools",
        "resources",
        "subscribe",
        "present",
        "agent",
      ]) as unknown,
    },
  });
  send({
    id: "c2",
    method: "capability",
    params: {
      op: "query",
      params: { dataset: "builds", limit: 5 },
      view_token: "forged",
      view_id: "forged",
      app_id: "other",
      expected_revision: "old",
    },
  });
  expect(await response("c2")).toMatchObject({
    ok: true,
    result: { rows: [{ id: 1 }] },
  });
  send({
    id: "c3",
    method: "capability",
    params: { op: "describe", params: {} },
  });
  expect(await response("c3")).toMatchObject({
    ok: true,
    result: { tools: [{ name: "search" }], datasets: [{ name: "builds" }] },
  });
  expect(commands.filter(({ action }) => action === "capability")).toEqual([
    {
      action: "capability",
      app_id: "board",
      expected_revision: "published",
      view_id: viewId(),
      view_token: "secret-1",
      binding_id: "binding",
      op: "query",
      params: { dataset: "builds", limit: 5 },
    },
    {
      action: "capability",
      app_id: "board",
      expected_revision: "published",
      view_id: viewId(),
      view_token: "secret-1",
      binding_id: "binding",
      op: "describe",
      params: {},
    },
  ]);
  expect(chats).toEqual(["owner", "owner"]);
  expect(JSON.stringify(frameMessages(post))).not.toContain("secret-1");
});

it("keeps resource review outside the frame and binds decisions to the live registration", async () => {
  const decisions: Record<string, unknown>[] = [];
  const { bus, viewId } = mockApp(
    undefined,
    true,
    "board",
    (command) => {
      if (command.action !== "view_resource") return;
      decisions.push(command);
      return HttpResponse.json({
        resource: command.resource,
        allowed: command.allow,
        generation: "uuid",
      });
    },
    [
      {
        driver: { type: "internal", topic: "refact.agents" },
        permissions: [{ type: "internal", topic: "refact.agents" }],
      },
      { driver: { type: "internal", topic: "refact.goal" }, permissions: [] },
    ],
  );
  const { user } = render(
    <AppSurface appId="board" bindingId="binding" chatId="owner" />,
    { store: startSurface(bus) },
  );
  const { send, post, response } = await readySurface();
  send({
    id: "c2",
    method: "view_resource",
    params: { resource: "agents", allow: true },
  });
  expect(await response("c2")).toMatchObject({
    ok: false,
    error: { code: "invalid_request" },
  });
  await user.click(
    screen.getByRole("button", { name: "Review chat access (0/1)" }),
  );
  expect(screen.queryByText("Allow goal")).toBeNull();
  expect(decisions).toEqual([]);
  await user.click(screen.getByRole("button", { name: "Allow agents" }));
  await user.click(
    await screen.findByRole("button", { name: "Revoke agents" }),
  );
  await screen.findByRole("button", { name: "Allow agents" });
  expect(decisions).toEqual(
    [true, false].map((allow) => ({
      action: "view_resource",
      resource: "agents",
      expected_revision: "published",
      view_id: viewId(),
      view_token: "secret-1",
      allow,
    })),
  );
  expect(JSON.stringify(frameMessages(post))).not.toContain("secret-1");
});

it("ends active subscriptions locally and refuses new reads even if revoke cannot reach the engine", async () => {
  let queries = 0;
  const { bus } = mockApp(
    undefined,
    true,
    "board",
    (command) => {
      if (command.action === "capability") {
        queries++;
        return HttpResponse.json({ data: { items: [] } });
      }
      if (command.action !== "view_resource") return;
      return command.allow
        ? HttpResponse.json({
            resource: "agents",
            allowed: true,
            generation: "uuid",
          })
        : HttpResponse.error();
    },
    [
      {
        driver: { type: "internal", topic: "refact.agents" },
        permissions: [{ type: "internal", topic: "refact.agents" }],
      },
    ],
  );
  const { user } = render(
    <AppSurface appId="board" bindingId="binding" chatId="owner" />,
    { store: startSurface(bus) },
  );
  const { send, post, response } = await readySurface();
  await user.click(screen.getByRole("button", { name: /Review chat access/ }));
  await user.click(screen.getByRole("button", { name: "Allow agents" }));
  const revoke = await screen.findByRole("button", { name: "Revoke agents" });
  send({
    id: "c2",
    method: "subscribe",
    params: { resource: "refact.agents" },
  });
  expect(await response("c2")).toMatchObject({ ok: true });
  await user.click(revoke);
  await screen.findByText(/Access was not confirmed/);
  expect(frameMessages(post)).toContainEqual(
    expect.objectContaining({
      method: "subscription",
      params: expect.objectContaining({ type: "end" }) as unknown,
    }),
  );
  send({
    id: "c3",
    method: "capability",
    params: { op: "resource", params: { resource: "agents" } },
  });
  expect(await response("c3")).toMatchObject({
    ok: false,
    error: { code: "denied" },
  });
  expect(queries).toBe(1);
});

it("surfaces broker denials to the frame and in the native surface", async () => {
  const { bus } = mockApp(undefined, true, "board", (command) =>
    command.action === "capability"
      ? HttpResponse.json(
          { error: "dataset secrets is not approved" },
          { status: 403 },
        )
      : undefined,
  );
  render(<AppSurface appId="board" bindingId="binding" chatId="owner" />, {
    store: startSurface(bus),
  });
  const { send, response } = await readySurface();
  send({
    id: "c2",
    method: "capability",
    params: { op: "query", params: { dataset: "secrets" } },
  });
  expect(await response("c2")).toMatchObject({
    ok: false,
    error: { code: "denied", message: "dataset secrets is not approved" },
  });
  expect(
    await screen.findByText(
      "App request denied: dataset secrets is not approved",
    ),
  ).toBeInTheDocument();
});

it("routes recipe replies to native review as proposals and never runs them", async () => {
  const commands: Record<string, unknown>[] = [];
  const scheduler: string[] = [];
  server.use(
    http.all("*/v1/scheduler/*", ({ request }) => {
      scheduler.push(`${request.method} ${new URL(request.url).pathname}`);
      return HttpResponse.json({ detail: "not found" }, { status: 404 });
    }),
  );
  const { bus } = mockApp(
    (command) => commands.push(command),
    true,
    "board",
    (command) =>
      command.action === "capability"
        ? HttpResponse.json({
            kind: "recipe_request",
            recipe_id: "nightly-build",
            arguments: { branch: "main" },
          })
        : undefined,
  );
  render(<AppSurface appId="board" bindingId="binding" chatId="owner" />, {
    store: startSurface(bus),
  });
  const { frame, send, response } = await readySurface();
  send({
    id: "c2",
    method: "capability",
    params: {
      op: "call",
      params: { tool: "run_recipe", arguments: { branch: "main" } },
    },
  });
  expect(await response("c2")).toMatchObject({
    ok: true,
    result: {
      kind: "recipe_request",
      recipe_id: "nightly-build",
      arguments: { branch: "main" },
      status: "proposed",
      executed: false,
    },
  });
  expect(
    await screen.findByRole("button", { name: "Review recipe" }),
  ).toBeInTheDocument();
  expect(screen.getByText("nightly-build")).toBeInTheDocument();
  expect(frame.srcdoc).not.toContain("Review recipe");
  send({
    id: "c3",
    method: "capability",
    params: {
      op: "call",
      params: { tool: "run_recipe", arguments: { branch: "dev" } },
    },
  });
  expect(await response("c3")).toMatchObject({
    ok: false,
    error: { code: "busy" },
  });
  expect(scheduler.filter((entry) => !entry.startsWith("GET"))).toEqual([]);
  expect(commands.filter(({ action }) => action === "capability")).toEqual([
    expect.objectContaining({
      op: "call",
      params: { tool: "run_recipe", arguments: { branch: "main" } },
    }),
    expect.objectContaining({
      op: "call",
      params: { tool: "run_recipe", arguments: { branch: "dev" } },
    }),
  ]);
});

it("routes agent presentation only from tool events and drops malformed payloads", async () => {
  const { bus } = mockApp();
  render(<AppSurface appId="board" bindingId="binding" chatId="owner" />, {
    store: startSurface(bus),
  });
  const { post } = await readySurface();
  const event = (seq: number, data: Record<string, unknown>) => ({
    generation: "stream",
    seq,
    kind: "app_event",
    data: {
      app_id: "board",
      binding_id: "binding",
      chat_id: "owner",
      channel: "present",
      ...data,
    },
  });
  act(() =>
    bus.pushViews(
      appViews([
        event(1, {
          data: {
            view: "timeline",
            selection: { id: 3 },
            view_token: "never",
          },
        }),
        event(2, { view_id: "other-view", data: { view: "spoofed" } }),
        event(3, { data: { view: "bad view" } }),
        event(4, { channel: "update", data: { view: "ignored" } }),
      ]),
      "owner",
    ),
  );
  const data = () =>
    frameMessages(post).filter((message) => message.method === "data");
  await waitFor(() => expect(data()).toHaveLength(5));
  expect(
    data()
      .map(({ params }) => params)
      .filter((params) => isAppRecord(params) && params.name === "present"),
  ).toEqual([
    { name: "present", payload: { view: "timeline", selection: { id: 3 } } },
  ]);
});

it("stages agent requests for the user's review without sending them", async () => {
  const commands: Record<string, unknown>[] = [];
  const paths: string[] = [];
  const track = ({ request }: { request: Request }) =>
    paths.push(new URL(request.url).pathname);
  server.events.on("request:start", track);
  try {
    const { bus } = mockApp(
      (command) => commands.push(command),
      true,
      "board",
      (command) =>
        command.action === "context_stage"
          ? HttpResponse.json({
              context_id: "ctx-1",
              label: command.label,
              text: command.text,
              captured_at: "2024-01-01T00:00:00Z",
              app_id: "board",
              binding_id: "binding",
              revision: "published",
            })
          : undefined,
    );
    const store = startSurface(bus);
    render(<AppSurface appId="board" bindingId="binding" chatId="owner" />, {
      store,
    });
    const { send, response } = await readySurface();
    send({
      id: "c2",
      method: "agent.request",
      params: {
        prompt: "Explain build 42",
        context: "rows: 3",
        label: "Builds",
      },
    });
    expect(await response("c2")).toMatchObject({
      ok: true,
      result: { staged: true, sent: false },
    });
    expect(
      commands.find(({ action }) => action === "context_stage"),
    ).toMatchObject({
      text: "Explain build 42\n\nrows: 3",
      label: "Builds",
      view_token: "secret-1",
    });
    expect(store.getState().apps.stagedByChat.owner).toEqual([
      expect.objectContaining({
        id: "ctx-1",
        title: "Builds",
        text: "Explain build 42\n\nrows: 3",
      }),
    ]);
    expect(paths.filter((path) => path.startsWith("/v1/chats"))).toEqual([]);
  } finally {
    server.events.removeListener("request:start", track);
  }
});

it("refuses agent requests and context from a standalone surface", async () => {
  const commands: Record<string, unknown>[] = [];
  const { bus } = mockApp((command) => commands.push(command));
  render(<AppSurface appId="board" />, { store: startSurface(bus) });
  const { send, response } = await readySurface();
  const ready = await response("c1");
  const features =
    isAppRecord(ready) && isAppRecord(ready.result)
      ? ready.result.features
      : [];
  expect(features).toContain("data");
  expect(features).not.toContain("agent");
  send({ id: "c2", method: "agent.request", params: { prompt: "Help" } });
  expect(await response("c2")).toMatchObject({
    ok: false,
    error: { code: "unsupported" },
  });
  expect(commands.some(({ action }) => action === "context_stage")).toBe(false);
});

it("polls subscriptions through the broker and ends them on denial", async () => {
  const commands: Record<string, unknown>[] = [];
  let polls = 0;
  const { bus } = mockApp(
    (command) => commands.push(command),
    true,
    "board",
    (command) => {
      if (command.action !== "capability") return;
      polls++;
      return polls === 1
        ? HttpResponse.json({ clean: true })
        : HttpResponse.json({ detail: "resource revoked" }, { status: 403 });
    },
  );
  render(<AppSurface appId="board" bindingId="binding" chatId="owner" />, {
    store: startSurface(bus),
  });
  const { post, send, response } = await readySurface();
  send({
    id: "c2",
    method: "subscribe",
    params: {
      resource: "git.status",
      options: { path: "src" },
      intervalMs: 2000,
    },
  });
  expect(await response("c2")).toMatchObject({
    ok: true,
    result: { subscription: "s1", data: { clean: true } },
  });
  expect(commands.filter(({ action }) => action === "capability")).toEqual([
    expect.objectContaining({
      op: "resource",
      view_token: "secret-1",
      params: { path: "src", resource: "git.status" },
    }),
  ]);
  const ends = () =>
    frameMessages(post)
      .filter((message) => message.method === "subscription")
      .map(({ params }) => params);
  await waitFor(
    () =>
      expect(ends()).toEqual([
        {
          subscription: "s1",
          type: "end",
          error: { code: "denied", message: "resource revoked" },
        },
      ]),
    { timeout: 5000 },
  );
  expect(polls).toBe(2);
  expect(
    screen.getByText("App request denied: resource revoked"),
  ).toBeInTheDocument();
});

it("ends subscriptions when the view is replaced and never fetches with the old token", async () => {
  const commands: Record<string, unknown>[] = [];
  const { bus } = mockApp(
    (command) => commands.push(command),
    false,
    "board",
    (command) =>
      command.action === "capability"
        ? HttpResponse.json({ token: command.view_token })
        : undefined,
  );
  const store = startSurface(bus);
  render(<AppSurface appId="board" />, { store });
  await waitFor(() => expect(bus.viewInterest()).toBeDefined());
  act(() => bus.pushViews(emptyViews));
  const { post, send, response } = await readySurface();
  send({
    id: "c2",
    method: "subscribe",
    params: { resource: "git.status", intervalMs: 2000 },
  });
  expect(await response("c2")).toMatchObject({
    ok: true,
    result: { subscription: "s1", data: { token: "secret-1" } },
  });
  act(() => bus.close());
  await waitFor(() => expect(bus.requests).toHaveLength(2));
  await waitFor(() =>
    expect(store.getState().eventBus.status).toBe("connected"),
  );
  act(() => bus.pushViews(emptyViews));
  await waitFor(() =>
    expect(commands).toContainEqual(
      expect.objectContaining({
        action: "view_presence",
        view_token: "secret-2",
      }),
    ),
  );
  const updates = () =>
    frameMessages(post)
      .filter((message) => message.method === "subscription")
      .map(({ params }) => params);
  await waitFor(
    () =>
      expect(updates()).toEqual([
        {
          subscription: "s1",
          type: "end",
          error: {
            code: "view_replaced",
            message: "The app view was replaced",
          },
        },
      ]),
    { timeout: 5000 },
  );
  expect(
    commands
      .filter(({ action }) => action === "capability")
      .map(({ view_token }) => view_token),
  ).toEqual(["secret-1"]);
});
