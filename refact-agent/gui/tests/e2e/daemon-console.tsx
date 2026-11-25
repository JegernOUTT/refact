import React from "react";
import { createRoot } from "react-dom/client";
import { Provider } from "react-redux";
import { http, HttpResponse } from "msw";
import { setupWorker } from "msw/browser";
import { setUpStore } from "../../src/app/store";
import { Theme } from "../../src/components/Theme";
import { DaemonDashboardShell } from "../../src/features/DaemonDashboard/DaemonDashboardShell";
import { ActivityRail } from "../../src/features/Workspace/ActivityRail/ActivityRail";
import { navigateDashboard } from "../../src/features/DaemonDashboard/dashboardSlice";
import type {
  DaemonEvent,
  EngineRow,
  LiveChatsSnapshot,
} from "../../src/services/refact/daemon";
import {
  topicKeyId,
  type BusFrame,
  type ControlRequest,
  type TopicKey,
} from "../../src/services/refact/eventBus/protocol";
import { startEventBus } from "../../src/services/refact/eventBus/store";
import "../../src/lib/render/web.css";
declare global {
  interface Window {
    daemonFixtureLogLines: number;
  }
}
window.daemonFixtureLogLines = 0;
const params = new URLSearchParams(location.search);
const showRail = params.get("rail") === "true";
const busPath = showRail ? "/v1/event-bus" : "/daemon/v1/event-bus";
const now = Date.now();
const workers = ["refact", "design-system", "research-notes"].map(
  (slug, i) => ({
    project_id: `p${i}`,
    slug,
    root: `/home/developer/projects/${slug}`,
    root_exists: true,
    pinned: i === 0,
    last_active_ms: now,
    state: i === 2 ? "stopped" : "ready",
    pid: i === 2 ? null : 1234 + i,
    http_port: i === 2 ? null : 8001 + i,
    lsp_port: null,
    lsp_clients: i === 0 ? 1 : 0,
    busy_chats: i === 0 ? 2 : 0,
    exec_running: 0,
    live_proxy_streams: 0,
    cron_next_fire_ms: null,
    idle_deadline_ms: null,
    last_status_report_ms: now,
    last_error: null,
  }),
);
let engines: EngineRow[] = workers.map((worker) => ({
  id: `managed:${worker.project_id}`,
  kind: "managed",
  label: worker.slug,
  project_id: worker.project_id,
  root: worker.root,
  state: worker.state,
  instance_id: null,
  http_port: worker.http_port,
  observe_only: false,
  log_stream: true,
  logs_unavailable_reason: null,
  observed_at_ms: now,
  error: null,
}));
engines.push({
  ...engines[0],
  id: "attached:fixture",
  kind: "attached",
  label: "IDE engine",
  project_id: null,
  root: "/home/developer/sandbox",
  observe_only: true,
  log_stream: false,
  logs_unavailable_reason: "Live logs unavailable",
});
const consoleTopic = {
  topic: "daemon.live_chats",
  scope: { kind: "daemon" },
} satisfies TopicKey;
const events: DaemonEvent[] = [
  {
    seq: 1,
    ts_ms: now,
    kind: "worker_ready",
    project_id: "p0",
    payload: { message: "Refact worker ready" },
  },
];

function consoleProjection() {
  return {
    schema_version: 1,
    engines,
    observations: engines.map(
      (engine, i): LiveChatsSnapshot["engines"][number] => ({
        engine_id: engine.id,
        status:
          engine.state === "stopped"
            ? "stopped"
            : engine.kind === "attached"
              ? "unsupported"
              : "available",
        coverage: "loaded_sessions",
        observed_at_ms: now,
        error:
          engine.kind === "attached"
            ? "Engine version does not support live session observation"
            : null,
        chats:
          i < 2
            ? [
                {
                  id: "same-id-across-engines",
                  title:
                    i === 0
                      ? "Improve daemon console"
                      : "Review component tokens",
                  mode: "agent",
                  session_state: i === 0 ? "generating" : "waiting_user_input",
                  paused: false,
                  project_root: engine.root,
                  updated_at_ms: now,
                  kind: "chat",
                },
              ]
            : [],
      }),
    ),
  };
}

const logLines = new Map<string, string[]>();
const fixtureStatus = {
  pid: 42,
  port: 8488,
  version: "8.7.0",
  started_at_ms: now - 3600000,
};
function snapshot(key: TopicKey): unknown {
  if (showRail) {
    if (key.scope.kind !== "project" || key.scope.project_id !== "fixture")
      return;
    if (key.topic === "chat.activity") return { chats: [] };
    if (key.topic === "workspace.git") return { roots: [] };
    if (key.topic === "apps.catalog") return { apps: [], diagnostics: [] };
    if (key.topic === "browser.status")
      return { running: false, connected: false, tabs: [] };
    return;
  }
  switch (key.topic) {
    case "daemon.identity":
      return fixtureStatus;
    case "daemon.workers":
      return workers;
    case "daemon.live_chats":
      return consoleProjection();
    case "daemon.events":
      return events;
    case "daemon.logs":
    case "project.logs": {
      const projectId =
        key.scope.kind === "project" ? key.scope.project_id : undefined;
      const project =
        projectId !== undefined
          ? workers.find((row) => row.project_id === projectId)
          : undefined;
      if (projectId !== undefined && !project) return;
      const id = topicKeyId(key);
      const lines = logLines.get(id) ?? [
        project
          ? `${project.slug} worker fixture connected`
          : "daemon console fixture connected",
      ];
      logLines.set(id, lines);
      return { lines, retention_boundary: false };
    }
  }
}

const sseHeaders = { "Content-Type": "text/event-stream" };
const encoder = new TextEncoder();
const encodeFrame = (frame: BusFrame) =>
  encoder.encode(`data: ${JSON.stringify(frame)}\n\n`);
type Session = {
  id: string;
  revision: number;
  keys: Map<string, TopicKey>;
  sequences: Map<string, number>;
  send: (frame: BusFrame) => void;
  close: () => void;
};
let session: Session | undefined;
let nextConnection = 0;

function publish(current: Session, key: TopicKey) {
  const id = topicKeyId(key);
  if (!current.keys.has(id)) return;
  const payload = snapshot(key);
  if (payload === undefined) {
    current.send({
      v: 1,
      topic: "_bus",
      type: "topic_error",
      payload: { ...key, code: "unsupported_topic" },
    });
    return;
  }
  const seq = (current.sequences.get(id) ?? 0) + 1;
  current.sequences.set(id, seq);
  current.send({
    v: 1,
    ...key,
    type: "snapshot",
    seq: String(seq),
    epoch: current.id,
    subscription_revision: current.revision,
    payload,
  });
}

const worker = setupWorker(
  http.get(`${location.origin}${busPath}`, ({ request }) => {
    session?.close();
    const id = `console-fixture-${++nextConnection}`;
    let cleanup: () => void;
    const body = new ReadableStream<Uint8Array>({
      start(controller) {
        cleanup = () => {
          clearInterval(timer);
          request.signal.removeEventListener("abort", close);
          if (session?.id === id) session = undefined;
        };
        const close = () => {
          cleanup();
          controller.close();
        };
        const current: Session = {
          id,
          revision: 0,
          keys: new Map(),
          sequences: new Map(),
          send: (frame) => controller.enqueue(encodeFrame(frame)),
          close,
        };
        const timer = setInterval(() => {
          current.send({ v: 1, topic: "_bus", type: "heartbeat", payload: {} });
          for (const [keyId, key] of current.keys) {
            const lines = logLines.get(keyId);
            if (lines) {
              lines.push(`fixture heartbeat ${lines.length}`);
              window.daemonFixtureLogLines++;
              publish(current, key);
            } else if (key.topic === "daemon.events") {
              events.push({
                seq: events.length + 1,
                ts_ms: Date.now(),
                kind: "worker_status",
                project_id: "p0",
                payload: { message: "Worker observation refreshed" },
              });
              publish(current, key);
            }
          }
        }, 3000);
        session = current;
        request.signal.addEventListener("abort", close, { once: true });
        current.send({
          v: 1,
          topic: "_bus",
          type: "hello",
          payload: {
            connection_id: id,
            identity: {
              kind: "daemon",
              instance_id: "fixture-daemon",
              ...(showRail && { project_id: "fixture" }),
            },
            heartbeat_interval_ms: 15000,
            heartbeat_deadline_ms: 45000,
          },
        });
      },
      cancel() {
        cleanup();
      },
    });
    return new HttpResponse(body, { headers: sseHeaders });
  }),
  http.post(`${location.origin}${busPath}/control`, async ({ request }) => {
    const control = (await request.json()) as ControlRequest;
    const current = session;
    if (!current || control.connection_id !== current.id)
      return new HttpResponse(null, { status: 404 });
    const added = [];
    if (control.replace) {
      const next = new Map<string, TopicKey>();
      for (const { topic, scope } of control.replace) {
        const key = { topic, scope };
        const id = topicKeyId(key);
        if (!current.keys.has(id)) added.push(key);
        next.set(id, key);
      }
      current.keys = next;
    }
    const ack = {
      request_id: control.request_id,
      subscription_revision: ++current.revision,
    };
    current.send({
      v: 1,
      topic: "_bus",
      type: "subscription_ack",
      payload: ack,
    });
    for (const key of [...added, ...(control.reset ?? [])])
      publish(current, key);
    return HttpResponse.json(ack);
  }),
  http.post("*/daemon/v1/engines/attach", async ({ request }) => {
    const body = (await request.json()) as { label?: string; port: number };
    const engine = {
      ...engines[3],
      id: `attached:${Date.now()}`,
      label: body.label || "Local engine",
      http_port: body.port,
    };
    engines.push(engine);
    if (session) publish(session, consoleTopic);
    return HttpResponse.json(engine);
  }),
  http.delete("*/daemon/v1/engines/:id", ({ params }) => {
    engines = engines.filter((engine) => engine.id !== params.id);
    if (session) publish(session, consoleTopic);
    return HttpResponse.json({ detached: true });
  }),
  http.get("*/daemon/v1/logs", () =>
    HttpResponse.text("daemon console fixture log\n"),
  ),
);
await worker.start({ onUnhandledRequest: "error", quiet: true });
if (showRail) window.history.replaceState(null, "", "/p/fixture/?rail=true");
const store = setUpStore({
  config: {
    host: "web",
    surface: showRail ? "workspace" : "dashboard",
    dev: true,
    engineServed: showRail,
    lspUrl: location.origin,
    lspPort: 4173,
    themeProps: {
      appearance: params.get("theme") === "light" ? "light" : "dark",
    },
  },
});
const page = params.get("page");
if (page === "engines" || page === "chats" || page === "activity")
  store.dispatch(navigateDashboard({ page, params: {} }));
store.dispatch(startEventBus());
createRoot(document.getElementById("refact-chat")!).render(
  <Provider store={store}>
    <Theme>{showRail ? <ActivityRail /> : <DaemonDashboardShell />}</Theme>
  </Provider>,
);
