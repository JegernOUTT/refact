import type { AppStore } from "../../../src/app/store";
import { fakeEventBus, frameData } from "../fakeEventBus";

const prefix = "/v1/browser/project/";
export const chat = "shell-fixture-chat";
export const firstTab = "shell-first";
const runtime = "shell-fixture-runtime";
const image = Uint8Array.from(
  atob(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
  ),
  (c) => c.charCodeAt(0),
);
const download = {
  download_id: "fixture-download",
  tab_id: firstTab,
  url: "http://shell.example/report",
  origin: "http://shell.example",
  filename: "report.txt",
  mime: "text/plain",
  total_bytes: 12,
  received_bytes: 12,
  state: "completed",
  actor: "user",
  started_ms: 1,
  finished_ms: 2,
  error: null,
  available: true,
};

function makeTab(tab_id: string, title: string, url: string) {
  return {
    tab_id,
    title,
    url,
    loading: false,
    progress: 1,
    can_go_back: true,
    can_go_forward: false,
    favicon_rev: 1,
    security: {
      level: "insecure",
      cert_checks: "on",
      mixed_content: false,
      source: "response",
    },
    zoom: 1,
    crashed: false,
    opener_tab_id: null as string | null,
    initiator: "user" as string,
    owner: { name: null, opened_by_chat: chat, last_chat: null },
    agent_access: "shared",
    agent: null,
    dialog: null,
    auth: null,
    chooser: null,
  };
}

const tabs = new Map([
  [firstTab, makeTab(firstTab, "Shell home", "http://shell.example/home")],
]);
let nextTab = 0;
let active = firstTab;
let seq = 0;
let frameSeq = 0;
const events = new Set<ReadableStreamDefaultController<Uint8Array>>();
const requests: { route: string; body: unknown; query: string }[] = [];
type Pane = {
  width: number;
  height: number;
  device_scale_factor: number;
  zoom?: number;
};
const panes = new Map<string, Pane>();
const encode = new TextEncoder();

function message(event: Record<string, unknown>) {
  return encode.encode(
    `id: ${seq}\ndata: ${JSON.stringify({
      ...event,
      v: 1,
      epoch: 1,
      runtime_id: runtime,
      seq,
    })}\n\n`,
  );
}

function emit(event: Record<string, unknown>) {
  seq += 1;
  for (const controller of events) controller.enqueue(message(event));
  bus.status(status());
}

function update(tab_id: string, patch: Partial<ReturnType<typeof makeTab>>) {
  Object.assign(tabs.get(tab_id) ?? {}, patch);
  emit({ type: "tab_updated", tab_id, patch });
}

function status() {
  return {
    project_id: "shell-fixture",
    runtime_id: runtime,
    running: true,
    connected: true,
    active_tab: active,
    tabs: [...tabs.values()].map((tab) => ({
      ...tab,
      active: tab.tab_id === active,
      name: null,
      opened_by_chat: chat,
      last_chat: null,
      last_used_ms: null,
    })),
  };
}

function stream() {
  let current: ReadableStreamDefaultController<Uint8Array>;
  return new Response(
    new ReadableStream<Uint8Array>({
      start(controller) {
        current = controller;
        events.add(controller);
        controller.enqueue(
          message({
            type: "snapshot",
            tabs: [...tabs.values()],
            downloads: [download],
          }),
        );
      },
      cancel() {
        events.delete(current);
      },
    }),
    { headers: { "Content-Type": "text/event-stream" } },
  );
}

function json(value: unknown, statusCode = 200) {
  return Response.json(value, { status: statusCode });
}

async function publishFrame(tab: string) {
  const pane = panes.get(tab);
  if (!pane || !bus.watching(tab)) return;
  const canvas = document.createElement("canvas");
  canvas.width = Math.round(pane.width * pane.device_scale_factor);
  canvas.height = Math.round(pane.height * pane.device_scale_factor);
  const blob = await new Promise<Blob | null>((resolve) =>
    canvas.toBlob(resolve, "image/jpeg"),
  );
  if (!blob) throw new Error("Fixture JPEG encode failed");
  bus.frame(tab, {
    tab_id: tab,
    runtime_id: runtime,
    title: tabs.get(tab)?.title,
    url: tabs.get(tab)?.url,
    mime: "image/jpeg",
    data: frameData(new Uint8Array(await blob.arrayBuffer())),
    width: canvas.width,
    height: canvas.height,
    spatial_input: true,
    spatial_revision: `fixture-visible-revision-${++frameSeq}`,
    viewport: pane,
  });
}

const bus = fakeEventBus("shell-fixture", {
  onFrameInterest: (tab) => void publishFrame(tab),
});

function popup() {
  const tab = {
    ...makeTab("shell-popup", "Page popup", "http://shell.example/popup"),
    opener_tab_id: firstTab,
    initiator: "page",
  };
  tabs.set(tab.tab_id, tab);
  emit({
    type: "tab_created",
    tab,
    opener_tab_id: firstTab,
    disposition: "popup",
    initiator: "page",
  });
}

export const fixture = {
  emit,
  update,
  popup,
  requests,
  publishFrame,
  unavailableFrame: bus.unavailableFrame,
};

export function startShellFixtureBus(store: AppStore) {
  bus.status(status());
  bus.start(store);
}
Object.assign(window, { shellFixture: fixture });
const realFetch = window.fetch.bind(window);
window.fetch = async (input, init) => {
  const request = input instanceof Request ? input : new Request(input, init);
  const url = new URL(request.url);
  const busReply = bus.handle(request);
  if (busReply) return busReply;
  if (!url.pathname.startsWith(prefix)) {
    if (url.pathname.startsWith("/v1/"))
      return json({ detail: "Not part of the shell fixture" }, 404);
    return realFetch(input, init);
  }
  const route = url.pathname.slice(prefix.length);
  const value: unknown =
    request.method === "POST"
      ? route === "uploads/chunk"
        ? await request.text()
        : await request.json()
      : null;
  const body = (value ?? {}) as Record<string, unknown>;
  requests.push({ route, body: value, query: url.search });
  const tab = typeof body.tab_id === "string" ? body.tab_id : active;
  switch (route) {
    case "events/subscribe":
      return stream();
    case "start":
      return json(status());
    case "resize": {
      const pane = body as Pane;
      panes.set(tab, pane);
      if (typeof pane.zoom === "number" && tabs.get(tab)?.zoom !== pane.zoom)
        update(tab, { zoom: pane.zoom });
      void publishFrame(tab);
      return json({ applied: true, owner_epoch: 1, zoom: pane.zoom ?? 1 });
    }
    case "viewer/release":
      return new Response(null, { status: 204 });
    case "favicon":
      return new Response(image, { headers: { "Content-Type": "image/png" } });
    case "tab": {
      if (body.op === "new") {
        const id = `shell-new-${++nextTab}`;
        const created = makeTab(
          id,
          `New fixture tab ${nextTab}`,
          "about:blank",
        );
        tabs.set(id, created);
        active = id;
        emit({
          type: "tab_created",
          tab: created,
          opener_tab_id: body.opener_tab_id ?? null,
          initiator: "user",
          disposition: "foreground",
        });
        return json({ ...status(), new_tab_id: id });
      }
      if (body.op === "close") {
        tabs.delete(tab);
        if (tab === active) active = firstTab;
        emit({ type: "tab_closed", tab_id: tab, reason: "user" });
        return json(status());
      }
      break;
    }
    case "navigate":
      if (typeof body.url === "string")
        update(tab, { url: body.url, loading: true, progress: 0.3 });
      if (body.op === "stop") update(tab, { loading: false, progress: 1 });
      return json(status());
    case "history/suggest":
      return json({
        items:
          body.q === "shell"
            ? [
                {
                  url: "http://shell.example/visited",
                  title: "Visited fixture",
                  typed: true,
                  source: "history",
                  score: 100,
                },
              ]
            : [],
      });
    case "dialog/respond":
      emit({
        type: "dialog_closed",
        tab_id: tab,
        dialog_id: body.dialog_id,
        by: "user",
      });
      return json({ ok: true });
    case "auth/respond":
      emit({
        type: "auth_resolved",
        tab_id: tab,
        auth_id: body.auth_id,
        by: body.action === "provide" ? "user" : "cancel",
      });
      return json({ ok: true });
    case "uploads/begin":
      return json({
        upload_id: "fixture-upload",
        chunk_bytes: 4,
        max_total_bytes: 1024,
      });
    case "uploads/chunk":
      return json({
        received_bytes:
          Number(url.searchParams.get("offset")) +
          (typeof value === "string" ? value.length : 0),
      });
    case "uploads/commit":
      emit({
        type: "file_chooser_closed",
        tab_id: firstTab,
        chooser_id: "chooser-it",
        by: "user",
      });
      return json({ ok: true, files: 1 });
    case "downloads/list":
      return json({ downloads: [download] });
    case "downloads/content":
      return new Response("fixture-data", {
        headers: { "Content-Type": "application/octet-stream" },
      });
    case "find":
      return json({
        find_seq: body.find_seq,
        matches: body.query ? 3 : 0,
        active: body.action === "next" ? 2 : body.query ? 1 : 0,
        capped: false,
      });
    case "context_menu":
      return json({
        prevented: false,
        timed_out: false,
        menu_token: "fixture-image-token",
        hit: {
          image: {
            src: "http://shell.example/image.png",
            alt: "Fixture image",
          },
          frame_url: "http://shell.example/home",
          can_go_back: true,
          can_go_forward: false,
        },
      });
    case "clipboard/copy_image":
      return new Response(image, { headers: { "Content-Type": "image/png" } });
    case "clipboard/copy":
      return json({ text: "fixture selection", html: null });
    case "clipboard/paste":
      return json({ mode: "paste_event" });
    case "input":
      return json(
        {
          ok: true,
          runtime_id: runtime,
          tab_id: tab,
          input_delivery: "sent",
          default_prevented: false,
          input: {
            state: "ready",
            reason: null,
            pending_events: 0,
            oldest_pending_ms: null,
            revision: requests.length,
            connection_epoch: 1,
            last_error: null,
          },
        },
        202,
      );
  }
  return json({ detail: `Unexpected fixture route: ${route}` }, 404);
};
