import type { DaemonEvent } from "../services/refact/daemon";
import { useBusProjection } from "../services/refact/eventBus/store";

export function useDaemonEventsStream() {
  return useBusProjection<DaemonEvent[]>({ topic: "daemon.events" });
}
