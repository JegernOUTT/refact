import { coreBusFixture } from "../../../__tests__/coreBusFixture";
import type { AppStore } from "../../../app/store";
import {
  startEventBus,
  stopEventBus,
} from "../../../services/refact/eventBus/store";
import { server } from "../../../utils/mockServer";

export const buddyBusConfig = {
  host: "web" as const,
  lspUrl: "http://127.0.0.1:8001",
  lspPort: 8001,
  themeProps: {},
};

type Frame = NonNullable<Parameters<typeof coreBusFixture>[0]>[number];

export function operatorFrame(
  status: unknown,
  extra: Record<string, unknown> = {},
  revision = 1,
): Frame {
  return {
    topic: "buddy.operator",
    payload: { schema_version: 1, revision, status, ...extra },
  };
}

export function supervisionFrame(
  context: unknown,
  mandates: { mandate_id: string; status: unknown }[] = [],
  revision = 1,
  privileged = true,
): Frame {
  return {
    topic: "buddy.supervision",
    payload: {
      schema_version: 1,
      revision,
      privileged,
      context,
      mandates,
      truncated: false,
    },
  };
}

export function installBuddyBus(initial: Frame[]) {
  const snapshots = [...initial];
  const bus = coreBusFixture(snapshots);
  server.use(...bus.handlers);
  return {
    ...bus,
    push(frame: Frame) {
      if (frame.type !== "delta") {
        const index = snapshots.findIndex(
          (entry) =>
            entry.topic === frame.topic && entry.variant === frame.variant,
        );
        if (index === -1) snapshots.push(frame);
        else snapshots[index] = frame;
      }
      bus.push(frame);
    },
  };
}

const stores = new Set<AppStore>();

export function startBuddyBus(store: AppStore): void {
  stores.add(store);
  store.dispatch(startEventBus());
}

export function stopBuddyBuses(): void {
  for (const store of stores) store.dispatch(stopEventBus());
  stores.clear();
}
