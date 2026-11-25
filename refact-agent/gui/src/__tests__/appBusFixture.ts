import { afterEach } from "vitest";
import { STUB_CAPS_RESPONSE } from "../__fixtures__/caps";
import { activeProvider } from "../__fixtures__/providers";
import type { AppStore } from "../app/store";
import { inactiveBuddyStateFrame } from "../features/Buddy/__tests__/inactiveBuddyStateFrame";
import type { useProviderReadiness } from "../hooks/useProvidersQuery";
import { startEventBus, stopEventBus } from "../services/refact/eventBus/store";
import { readBusSse } from "../services/refact/eventBus/transport";
import type { TaskMeta } from "../services/refact/tasks";
import { isRecord } from "../utils/isRecord";
import { server } from "../utils/mockServer";
import { coreBusFixture } from "./coreBusFixture";

export function taskMeta(id: string, name: string): TaskMeta {
  return {
    id,
    name,
    status: "active",
    created_at: "2026-07-18T00:00:00Z",
    updated_at: "2026-07-18T01:00:00Z",
    cards_total: 0,
    cards_done: 0,
    cards_failed: 0,
    agents_active: 0,
  };
}

function ideHostBridge(engine: string) {
  let session: AbortController | undefined;
  let connectionId: string | undefined;

  let receive: ((message: unknown) => void) | undefined;
  let tuple:
    | { openId: number; sessionId: number; attachmentGeneration: number }
    | undefined;
  const previous = window.refactIntellijEventBusV1;
  const deliver = (payload: unknown) =>
    receive?.({ type: "eventBus/frame", ...tuple, payload });
  const open = () => {
    session?.abort();
    const current = new AbortController();
    session = current;
    connectionId = undefined;
    void fetch(`${engine}/v1/event-bus`, {
      signal: current.signal,
      headers: { Accept: "text/event-stream" },
    })
      .then((response) => {
        if (!response.body) throw new Error("Event bus stream has no body");
        return readBusSse(response.body, (frame) => {
          if (current.signal.aborted) return;
          if (frame.topic === "_bus" && frame.type === "hello")
            connectionId = frame.payload.connection_id;
          deliver(frame);
        });
      })
      .catch((error: unknown) => {
        if (!current.signal.aborted) throw error;
      });
  };
  const control = (payload: unknown) => {
    if (!session || connectionId === undefined || !isRecord(payload))
      throw new Error("Invalid event bus control from the GUI");
    const { signal } = session;
    void fetch(`${engine}/v1/event-bus/control`, {
      method: "POST",
      signal,
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ ...payload, connection_id: connectionId }),
    }).catch((error: unknown) => {
      if (!signal.aborted) throw error;
    });
  };

  window.refactIntellijEventBusV1 = {
    subscribe(listener) {
      receive = listener;
      return () => {
        if (receive === listener) receive = undefined;
      };
    },
    send(message) {
      if (
        message.type === "eventBus/ready" &&
        typeof message.openId === "number"
      ) {
        tuple = {
          openId: message.openId,
          sessionId: message.openId,
          attachmentGeneration: 1,
        };
        receive?.({ type: "eventBus/opened", ...tuple });
        open();
      } else if (tuple && message.openId === tuple.openId) {
        if (message.type === "eventBus/cancelOpen") session?.abort();
        else if (
          message.sessionId === tuple.sessionId &&
          message.attachmentGeneration === tuple.attachmentGeneration
        ) {
          if (
            message.type === "eventBus/control" &&
            message.connectionId === connectionId
          )
            control(message.payload);
          else if (message.type === "eventBus/dispose") session?.abort();
        }
      }
    },
  };

  return () => {
    window.refactIntellijEventBusV1 = previous;
    session?.abort();
  };
}

const started = new Set<AppStore>();
let disposeIdeHost: (() => void) | undefined;

function stopStarted() {
  for (const store of started) store.dispatch(stopEventBus());
  started.clear();
}

afterEach(() => {
  stopStarted();
  disposeIdeHost?.();
  disposeIdeHost = undefined;
});

export function appBus({
  roots = ["/tmp/refact-test"],
  tasks = [],
}: {
  roots?: string[];
  tasks?: TaskMeta[];
} = {}) {
  const { name, base_provider, enabled, has_credentials, status } =
    activeProvider;
  const readiness: NonNullable<
    ReturnType<typeof useProviderReadiness>["data"]
  > = {
    providers: [{ name, base_provider, enabled, has_credentials, status }],
  };
  const bus = coreBusFixture([
    {
      topic: "workspace.roots",
      payload: { workspace_roots: roots, project_root: null },
    },
    {
      topic: "history.list",
      payload: {
        trajectories: [],
        pagination: { next_cursor: null, has_more: false, total_count: 0 },
      },
    },
    { topic: "tasks.list", payload: { type: "snapshot", seq: 0, tasks } },
    {
      topic: "worker.health",
      payload: { state: "ready", instance_id: "worker-test" },
    },
    {
      topic: "catalog.caps",
      payload: { schema_version: 1, sections: { caps: STUB_CAPS_RESPONSE } },
    },
    { topic: "provider.catalog", payload: { providers: [activeProvider] } },
    { topic: "provider.readiness", payload: readiness },
    {
      topic: "catalog.modes",
      payload: { schema_version: 1, sections: { modes: { modes: [] } } },
    },
    { topic: "chat.activity", payload: { chats: [] } },
    inactiveBuddyStateFrame,
  ]);
  server.use(...bus.handlers);

  return {
    ...bus,
    start(store: AppStore) {
      const { host, lspPort } = store.getState().config;
      stopStarted();
      if (host !== "web")
        disposeIdeHost ??= ideHostBridge(`http://127.0.0.1:${lspPort}`);
      started.add(store);
      store.dispatch(startEventBus());
    },
  };
}
