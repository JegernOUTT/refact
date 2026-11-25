import { http, HttpResponse } from "msw";
import {
  createElement,
  type ComponentProps,
  type PropsWithChildren,
  type ReactElement,
} from "react";
import { Provider } from "react-redux";
import type { act as DomAct } from "react-dom/test-utils";
import { afterEach, vi } from "vitest";
import { coreBusFixture } from "../../../__tests__/coreBusFixture";
import { setUpStore } from "../../../app/store";
import {
  startEventBus,
  stopEventBus,
} from "../../../services/refact/eventBus/store";
import { server } from "../../../utils/mockServer";
import {
  act as rtlAct,
  cleanup,
  render,
  renderHook,
} from "../../../utils/test-utils";

export const act = rtlAct as typeof DomAct;

type Frame = NonNullable<Parameters<typeof coreBusFixture>[0]>[number];
type Topic = Extract<
  Frame["topic"],
  "buddy.approvals" | "buddy.decisions" | "buddy.work" | "buddy.attention"
>;

export const nativeBuddyConfig = {
  host: "web" as const,
  lspUrl: "http://127.0.0.1:8001",
  lspPort: 8001,
  themeProps: {},
};

export function nativeBuddySnapshot(
  topic: Topic,
  body: Record<string, unknown>,
  revision = 1,
): Frame {
  const fields = {
    "buddy.approvals": { receipts: [] },
    "buddy.decisions": { recent: [] },
    "buddy.work": {},
    "buddy.attention": {},
  };
  return {
    topic,
    payload: {
      schema_version: 1,
      revision,
      status: "ready",
      truncated: false,
      ...fields[topic],
      ...body,
    },
  };
}

const stores = new Set<ReturnType<typeof setUpStore>>();
const dispose = new Set<() => void>();

afterEach(() => {
  cleanup();
  for (const store of stores) store.dispatch(stopEventBus());
  for (const stop of dispose) stop();
  stores.clear();
  dispose.clear();
  vi.useRealTimers();
});

export function installNativeBuddyBus(
  initial: Frame[],
  { heartbeat = false } = {},
) {
  const snapshots = [...initial];
  const bus = coreBusFixture(snapshots);
  const [open, control] = bus.handlers;
  const requests: string[] = [];
  const recordRequest = ({ request }: { request: Request }) => {
    const path = new URL(request.url).pathname;
    if (/\/v1\/buddy(?:\/|$)/.test(path))
      requests.push(`${request.method} ${path}`);
  };
  server.events.on("request:start", recordRequest);
  dispose.add(() => {
    bus.close();
    server.events.removeListener("request:start", recordRequest);
  });
  if (heartbeat) {
    const tick = new TextEncoder().encode(
      'data: {"v":1,"topic":"_bus","type":"heartbeat","payload":{}}\n\n',
    );
    server.use(
      http.get("*/v1/event-bus", async ({ request, requestId }) => {
        const result = await open.run({ request, requestId });
        const response = result?.response;
        if (!response?.body)
          throw new Error("Core event bus fixture produced no stream");
        let timer: ReturnType<typeof setInterval>;
        const stop = () => clearInterval(timer);
        const body = response.body.pipeThrough(
          new TransformStream<Uint8Array, Uint8Array>({
            start(controller) {
              timer = setInterval(() => controller.enqueue(tick), 15_000);
              request.signal.addEventListener("abort", stop, { once: true });
              dispose.add(stop);
            },
            flush: stop,
          }),
        );
        return new HttpResponse(body, { headers: response.headers });
      }),
      control,
    );
  } else {
    server.use(...bus.handlers);
  }
  function setSnapshot(frame: Frame) {
    const index = snapshots.findIndex(
      ({ topic, variant }) =>
        topic === frame.topic && variant === frame.variant,
    );
    if (index < 0) snapshots.push(frame);
    else snapshots[index] = frame;
  }
  return {
    ...bus,
    buddyRequests: requests,
    setSnapshot,
    push(frame: Frame) {
      return act(() => {
        if (frame.type !== "delta") setSnapshot(frame);
        bus.push(frame);
        return Promise.resolve();
      });
    },
  };
}

function nativeBuddyStore() {
  const store = setUpStore({ config: nativeBuddyConfig });
  stores.add(store);
  return store;
}

export function renderNativeBuddy(ui: ReactElement) {
  const store = nativeBuddyStore();
  const view = render(ui, { store });
  store.dispatch(startEventBus());
  return view;
}

export function renderNativeBuddyHook<T>(hook: () => T) {
  const store = nativeBuddyStore();
  const view = renderHook(hook, {
    wrapper: ({ children }: PropsWithChildren) =>
      createElement(
        Provider,
        { store } as ComponentProps<typeof Provider>,
        children,
      ),
  });
  store.dispatch(startEventBus());
  return { ...view, store };
}
