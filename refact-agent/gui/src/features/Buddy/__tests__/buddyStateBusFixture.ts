import { http, HttpResponse } from "msw";
import { afterEach, onTestFinished } from "vitest";
import { coreBusFixture } from "../../../__tests__/coreBusFixture";
import type { AppStore, RootState } from "../../../app/store";
import { server } from "../../../utils/mockServer";
import { setBuddyStateProjection } from "../buddySlice";
import {
  parseBuddyStateSnapshot,
  type BuddyStateBody,
} from "../bus/statePayload";
import type { BuddySnapshot } from "../types";
import {
  buddyBusConfig,
  installBuddyBus,
  operatorFrame,
  startBuddyBus,
  stopBuddyBuses,
} from "./buddyBusFixture";
import { makeSnapshot, operatorStatus } from "./buddyHomeFixtures";

type Frame = NonNullable<Parameters<typeof coreBusFixture>[0]>[number];
type StateExtras = Partial<Omit<BuddyStateBody, "snapshot">>;
type OperatorStatus = ReturnType<typeof operatorStatus>;

export function buddyStateFrame(
  snapshot = makeSnapshot(),
  extras: StateExtras = {},
  revision = 1,
): Frame {
  const body: BuddyStateBody = {
    enabled: snapshot.enabled,
    service: "ready",
    snapshot: { active_drafts: [], ...snapshot },
    speech_decisions: snapshot.state.speech_decisions ?? [],
    activities: snapshot.state.recent_activities,
    conversations: { entries: [], diagnostics: null },
    receipts: { receipts: [], next_after: null, authority: "legacy" },
    briefing: { briefing: null, authority: "legacy" },
    opportunities: {
      opportunities: snapshot.opportunities ?? snapshot.state.opportunities,
      next_after: null,
      authority: "legacy",
    },
    truncated: false,
    ...extras,
  };
  return {
    topic: "buddy.state",
    payload: { schema_version: 1, revision, ...body },
  };
}

export function seedBuddyState(
  store: AppStore,
  snapshot: BuddySnapshot,
  extras?: StateExtras,
) {
  store.dispatch(
    setBuddyStateProjection(
      parseBuddyStateSnapshot(buddyStateFrame(snapshot, extras).payload),
    ),
  );
}

afterEach(stopBuddyBuses);

export function attachBuddyTestBus(
  store: AppStore,
  frames: Frame[] = [],
  status: OperatorStatus = operatorStatus("disabled"),
  withHeartbeat = false,
) {
  const bus = installBuddyBus(
    frames.some(({ topic }) => topic === "buddy.operator")
      ? frames
      : [operatorFrame(status), ...frames],
  );
  const heartbeat = withHeartbeat ? keepBuddyBusAlive(bus) : undefined;
  startBuddyBus(store);
  onTestFinished(() => {
    bus.close();
  });
  return { ...bus, heartbeat };
}

export function withBuddyWebConfig(config: Partial<RootState["config"]> = {}) {
  return { ...config, ...buddyBusConfig };
}

function keepBuddyBusAlive(bus: ReturnType<typeof coreBusFixture>) {
  const heartbeats = new Set<() => void>();
  const [stream] = bus.handlers;
  const encoder = new TextEncoder();
  const heartbeat = encoder.encode(
    'data: {"v":1,"topic":"_bus","type":"heartbeat","payload":{}}\n\n',
  );
  server.use(
    http.get("*/v1/event-bus", async ({ request, requestId }) => {
      const upstream = await stream.run({ request, requestId });
      const source = upstream?.response?.body;
      if (!source) throw new Error("Missing core event bus stream");
      const response = source.pipeThrough(
        new TransformStream<Uint8Array, Uint8Array>({
          start(controller) {
            const send = () => controller.enqueue(heartbeat);
            heartbeats.add(send);
            request.signal.addEventListener(
              "abort",
              () => heartbeats.delete(send),
              { once: true },
            );
          },
        }),
      );
      return new HttpResponse(response, {
        headers: { "Content-Type": "text/event-stream" },
      });
    }),
  );
  return () => {
    for (const send of heartbeats) send();
  };
}
